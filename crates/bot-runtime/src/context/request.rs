//! Per-adapter host-authenticated request context rendered into the system prompt.
//!
//! Only host-verified identifiers from `RunContext` and `Snapshot` enter this section, never
//! caller-supplied payload text; the exceptions are chat display names, which are cleaned, quoted,
//! and marked unverified. Every value is scrubbed to a single control-free line so
//! malformed identifiers or attachment refs cannot forge prompt headings or instructions.

use bot_core::{
    intake::SCHEDULED_FOR_MS,
    profile::{Adapter, Snapshot},
    state::{ConversationKind, RunContext, RunOrigin},
};
use serde_json::Value;
use std::time::{Duration, UNIX_EPOCH};

const MAX_ATTACHMENTS_SHOWN: usize = 16;
const MAX_FIELD_CHARS: usize = 320;

fn clean(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len().min(MAX_FIELD_CHARS));
    for (count, ch) in trimmed.chars().enumerate() {
        if count >= MAX_FIELD_CHARS {
            out.push('…');
            break;
        }
        if ch.is_control() || matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    out
}

fn push(lines: &mut Vec<String>, key: &str, value: &str) {
    let value = clean(value);
    if !value.is_empty() {
        lines.push(format!("- {key}: {value}"));
    }
}

/// A name people pick for themselves or a channel, which must never be mistaken for the identity beside it.
fn push_name(lines: &mut Vec<String>, key: &str, name: Option<&String>) {
    if let Some(name) = name {
        let quoted = Value::from(name.as_str());
        push(lines, key, &format!("{quoted} (self-chosen, unverified)"));
    }
}

fn push_chat_requester(lines: &mut Vec<String>, run: &RunContext) {
    push(lines, "requester", &run.principal.0);
    push_name(lines, "requester_name", run.intake.sender_name.as_ref());
}

const SLACK_FORMAT: &str =
    "Slack Markdown (headings, lists, tables, links, code); write people and channels by name";

/// Tells the model when staying silent is a valid answer; the store drops a final `<quiet>` for these root runs only.
fn push_silence(lines: &mut Vec<String>, run: &RunContext) {
    if !run.intake.quiet || run.attempt.run != run.root {
        return;
    }
    let (key, value) = match run.origin {
        RunOrigin::Message => (
            "addressed_to_you",
            "no, nobody called you in this message. Reply with exactly <quiet>, which posts nothing, unless it clearly asks you for something or goes on with what you were doing here. Thanks, agreement, remarks, words for someone else, and anything doubtful get <quiet>",
        ),
        _ => (
            "silence",
            "when there is nothing worth reporting, reply with exactly <quiet> and nothing is posted",
        ),
    };
    push(lines, key, value);
}

fn slack_workspace<'a>(snapshot: &'a Snapshot, run: &'a RunContext) -> Option<&'a str> {
    match snapshot.bindings.get(&run.binding).map(|b| &b.source) {
        Some(Adapter::SlackChannel { workspace, .. } | Adapter::SlackDm { workspace }) => {
            Some(workspace.as_str())
        }
        _ => run
            .principal
            .0
            .strip_prefix("slack:")
            .and_then(|rest| rest.split_once('/'))
            .map(|(workspace, _)| workspace),
    }
}

fn push_attachments(lines: &mut Vec<String>, attachments: &[String]) {
    let shown: Vec<String> = attachments
        .iter()
        .take(MAX_ATTACHMENTS_SHOWN)
        .map(|item| clean(item))
        .filter(|item| !item.is_empty())
        .collect();
    if shown.is_empty() {
        return;
    }
    let extra = attachments.len().saturating_sub(MAX_ATTACHMENTS_SHOWN);
    if extra > 0 {
        lines.push(format!(
            "- attachments: {} (+{extra} more)",
            shown.join(", ")
        ));
    } else {
        lines.push(format!("- attachments: {}", shown.join(", ")));
    }
}

/// When the schedule that fired this run meant it to happen; only host-built payloads of those runs carry it.
fn push_due(lines: &mut Vec<String>, snapshot: &Snapshot, run: &RunContext) {
    if !matches!(run.origin, RunOrigin::Schedule | RunOrigin::Wake) {
        return;
    }
    let due = serde_json::from_str::<Value>(&run.work.input.0)
        .ok()
        .and_then(|body| body.get(SCHEDULED_FOR_MS)?.as_u64());
    if let Some(ms) = due {
        let at = UNIX_EPOCH + Duration::from_millis(ms);
        push(
            lines,
            "scheduled_for",
            &super::clock(at, &snapshot.timezone),
        );
    }
}

/// Renders `## Request Context` tailored to the authenticated intake channel and origin.
pub(super) fn section(snapshot: &Snapshot, run: &RunContext) -> String {
    let mut lines = vec!["## Request Context".to_owned()];
    // A brief agent is given no file of the message, so none is named either.
    let files: &[String] = if snapshot.is_brief(&run.agent) {
        &[]
    } else {
        &run.work.attachments
    };
    match &run.conversation.kind {
        ConversationKind::Channel => {
            let telegram_bot = match snapshot.bindings.get(&run.binding).map(|b| &b.source) {
                Some(Adapter::TelegramGroups { bot }) => Some(bot.as_str()),
                _ => None,
            };
            if let Some(bot) = telegram_bot {
                push(&mut lines, "channel", "telegram-group");
                push(&mut lines, "origin", run.origin.as_str());
                push(&mut lines, "bot", bot);
                push(&mut lines, "binding", &run.binding.0);
                let chat_id = run
                    .conversation
                    .id
                    .split_once('/')
                    .map_or(run.conversation.id.as_str(), |(_, chat)| chat);
                push(&mut lines, "chat_id", chat_id);
                if let Some(topic) = &run.conversation.thread {
                    push(&mut lines, "topic_id", topic);
                }
                if let Some(message_id) = &run.intake.message_id {
                    push(&mut lines, "message_id", message_id);
                }
                if let Some(reply_id) = &run.intake.reply_to_message_id {
                    push(&mut lines, "reply_to_message_id", reply_id);
                }
                push_chat_requester(&mut lines, run);
                push(
                    &mut lines,
                    "format",
                    "plain text only (no Markdown; keep replies brief and direct)",
                );
                push_attachments(&mut lines, files);
            } else {
                push(&mut lines, "channel", "slack-channel");
                push(&mut lines, "origin", run.origin.as_str());
                if let Some(ws) = slack_workspace(snapshot, run) {
                    push(&mut lines, "workspace", ws);
                }
                push(&mut lines, "binding", &run.binding.0);
                if let Some((team, channel)) = run.conversation.id.split_once('/') {
                    push(&mut lines, "team_id", team);
                    push(&mut lines, "channel_id", channel);
                } else {
                    push(&mut lines, "channel_id", &run.conversation.id);
                }
                push_name(&mut lines, "channel_name", run.intake.channel_name.as_ref());
                if let Some(thread) = &run.conversation.thread {
                    push(&mut lines, "thread_ts", thread);
                }
                if let Some(ts) = &run.intake.message_ts {
                    push(&mut lines, "message_ts", ts);
                }
                push_chat_requester(&mut lines, run);
                push(&mut lines, "format", SLACK_FORMAT);
                push_attachments(&mut lines, files);
            }
        }
        ConversationKind::Direct => {
            let telegram_bot = match snapshot.bindings.get(&run.binding).map(|b| &b.source) {
                Some(Adapter::TelegramDm { bot }) => Some(bot.as_str()),
                _ => None,
            };
            if let Some(bot) = telegram_bot {
                push(&mut lines, "channel", "telegram-dm");
                push(&mut lines, "origin", run.origin.as_str());
                push(&mut lines, "bot", bot);
                push(&mut lines, "binding", &run.binding.0);
                let chat_id = run
                    .conversation
                    .id
                    .split_once('/')
                    .map_or(run.conversation.id.as_str(), |(_, chat)| chat);
                push(&mut lines, "chat_id", chat_id);
                if let Some(message_id) = &run.intake.message_id {
                    push(&mut lines, "message_id", message_id);
                }
                if let Some(reply_id) = &run.intake.reply_to_message_id {
                    push(&mut lines, "reply_to_message_id", reply_id);
                }
                push_chat_requester(&mut lines, run);
                push(
                    &mut lines,
                    "format",
                    "plain text only (no Markdown; keep replies brief and direct)",
                );
                push_attachments(&mut lines, files);
            } else {
                push(&mut lines, "channel", "slack-dm");
                push(&mut lines, "origin", run.origin.as_str());
                if let Some(ws) = slack_workspace(snapshot, run) {
                    push(&mut lines, "workspace", ws);
                }
                push(&mut lines, "binding", &run.binding.0);
                push(&mut lines, "channel_id", &run.conversation.id);
                if let Some(thread) = &run.conversation.thread {
                    push(&mut lines, "thread_ts", thread);
                }
                if let Some(ts) = &run.intake.message_ts {
                    push(&mut lines, "message_ts", ts);
                }
                push_chat_requester(&mut lines, run);
                push(&mut lines, "format", SLACK_FORMAT);
                push_attachments(&mut lines, files);
            }
        }
        ConversationKind::Cli => {
            push(&mut lines, "channel", "cli");
            push(&mut lines, "origin", run.origin.as_str());
            push(&mut lines, "binding", &run.binding.0);
            push(&mut lines, "account", &run.conversation.id);
            if let Some(thread) = &run.conversation.thread {
                push(&mut lines, "thread", thread);
            }
            push(&mut lines, "requester", &run.principal.0);
            push_attachments(&mut lines, files);
        }
        ConversationKind::Http => {
            if let Some(api) = &run.api {
                push(&mut lines, "channel", "openai-api");
                push(&mut lines, "origin", run.origin.as_str());
                push(&mut lines, "binding", &run.binding.0);
                push(&mut lines, "endpoint", &api.endpoint);
                push(&mut lines, "model", &api.model);
                push(&mut lines, "requester", &run.principal.0);
            } else {
                push(&mut lines, "channel", "http-webhook");
                push(&mut lines, "origin", run.origin.as_str());
                push(&mut lines, "binding", &run.binding.0);
                push(&mut lines, "endpoint", &run.conversation.id);
                if let Some((method, path)) = &run.intake.http_route {
                    push(&mut lines, "route", &format!("{method} {path}"));
                }
                if let Some(request_id) = &run.conversation.thread {
                    push(&mut lines, "request_id", request_id);
                }
                push(&mut lines, "requester", &run.principal.0);
                push_attachments(&mut lines, files);
            }
        }
        ConversationKind::Scheduled => {
            push(&mut lines, "channel", "scheduled");
            push(&mut lines, "origin", run.origin.as_str());
            let trigger = run
                .trigger
                .as_ref()
                .map_or(run.conversation.id.as_str(), |t| t.id.as_str());
            push(&mut lines, "trigger", trigger);
            push(&mut lines, "requester", &run.principal.0);
        }
    }
    push_due(&mut lines, snapshot, run);
    push_silence(&mut lines, run);
    // Information only: tools and the broker enforce it. Titles are one validated line each, so no truncation.
    if let Some(access) = bot_core::access::summary(snapshot, &run.principal) {
        lines.push(format!("- access: {access}"));
    }
    lines.join("\n")
}
