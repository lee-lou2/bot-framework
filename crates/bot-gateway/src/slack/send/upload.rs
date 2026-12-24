//! Three-step external file upload. Only the completion publishes, so a text never depends on the steps before it.

use super::{SlackSender, Step, UNKNOWN_ERRORS, step};
use crate::{
    delivery::Delivery,
    reply::{Attachment, FILE_MISSING, ReplyBody},
    slack::{
        api::{Body, Raw},
        blocks::{md_to_mrkdwn, neutralize},
    },
};
use bot_core::{
    id::{ProfileId, RunId},
    intake::{DeliveryKey, NotSentReason},
};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex, time::Duration};

/// The longest the steps before the completion may take, which leaves the text its turn within one delivery.
const PLACE_BUDGET: Duration = Duration::from_secs(60);
const MAX_TOLD: usize = 64;

pub(super) struct Uploads {
    pub(super) budget: Duration,
    /// Runs already told that a file is missing, oldest first, with the receipt of the line that told them.
    told: Mutex<VecDeque<(ProfileId, RunId, String)>>,
}

impl Default for Uploads {
    fn default() -> Self {
        Self {
            budget: PLACE_BUDGET,
            told: Mutex::default(),
        }
    }
}

/// Why nothing was shared.
enum Unshared {
    /// Slack said no.
    Refused(String),
    /// A step did not go through; the same body may work on a later try.
    Trouble {
        reason: NotSentReason,
        retry_after: Option<Duration>,
    },
}

impl Unshared {
    /// A step that answered without what the next one needs, or that took too long.
    const BROKEN: Self = Self::Trouble {
        reason: NotSentReason::BeforeWrite,
        retry_after: None,
    };

    fn of(raw: &Raw) -> Self {
        match (refused_code(raw), raw) {
            (Some(code), _) => Self::Refused(code),
            (None, Raw::RateLimited(wait)) => Self::Trouble {
                reason: NotSentReason::RateLimited,
                retry_after: Some(*wait),
            },
            (None, _) => Self::BROKEN,
        }
    }
}

/// The error code of an answer that says Slack did nothing, as opposed to one that leaves it open.
fn refused_code(raw: &Raw) -> Option<String> {
    match raw {
        Raw::Error(code) if !UNKNOWN_ERRORS.contains(&code.as_str()) => Some(code.clone()),
        _ => None,
    }
}

fn upload_slot(value: &Value) -> Option<(String, String)> {
    let url = value["upload_url"].as_str().filter(|url| !url.is_empty())?;
    let id = value["file_id"].as_str().filter(|id| !id.is_empty())?;
    Some((url.to_owned(), id.to_owned()))
}

/// Confirms upload completion only if the returned file IDs exactly match the unique requested IDs.
pub(super) fn files_receipt(channel: &str, value: &Value, requested: &[&str]) -> Option<String> {
    if !unique_ids(requested) {
        return None;
    }
    let mut returned = value["files"]
        .as_array()?
        .iter()
        .map(|file| file["id"].as_str())
        .collect::<Option<Vec<&str>>>()?;
    returned.sort_unstable();
    let mut wanted = requested.to_vec();
    wanted.sort_unstable();
    (returned == wanted).then(|| format!("{channel}:{}", requested.join(",")))
}

fn unique_ids(ids: &[&str]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    ids.iter().all(|id| !id.is_empty() && seen.insert(*id))
}

impl SlackSender {
    /// Three-step external upload; only `files.completeUploadExternal` publishes to the channel.
    pub(super) async fn upload(
        &self,
        token: &str,
        channel: &str,
        thread: Option<&str>,
        key: &DeliveryKey,
        body: &ReplyBody,
    ) -> Delivery {
        let place = self.place(token, &body.attachments);
        let placed = tokio::time::timeout(self.uploads.budget, place)
            .await
            .unwrap_or(Err(Unshared::BROKEN));
        let files = match placed {
            Ok(files) => files,
            Err(why) => {
                return self.unshared(token, channel, thread, key, body, why).await;
            }
        };
        let mut form = vec![
            ("files", Value::Array(files.clone()).to_string()),
            ("channel_id", channel.to_owned()),
        ];
        if let Some(thread) = thread {
            form.push(("thread_ts", thread.to_owned()));
        }
        if let Some(text) = &body.text {
            // A file comment takes mrkdwn, not the markdown a plain reply is posted as.
            form.push(("initial_comment", neutralize(&md_to_mrkdwn(text))));
        }
        let ids: Vec<&str> = files.iter().filter_map(|f| f["id"].as_str()).collect();
        let raw = self
            .creds
            .call("files.completeUploadExternal", token, Body::Form(form))
            .await;
        if let Some(code) = refused_code(&raw) {
            let why = Unshared::Refused(code);
            return self.unshared(token, channel, thread, key, body, why).await;
        }
        match step(raw, |v| files_receipt(channel, v, &ids)) {
            Step::Done(delivery) => delivery,
            Step::Format => Delivery::Rejected,
        }
    }

    /// Puts the bytes in Slack's storage. The channel shows nothing until the completion names them.
    async fn place(&self, token: &str, attachments: &[Attachment]) -> Result<Vec<Value>, Unshared> {
        let mut files: Vec<Value> = Vec::new();
        for attachment in attachments {
            let form = vec![
                ("filename", attachment.name.clone()),
                ("length", attachment.data.len().to_string()),
            ];
            let slot = self
                .creds
                .call("files.getUploadURLExternal", token, Body::Form(form))
                .await;
            let (url, id) = match &slot {
                Raw::Ok(value) => upload_slot(value).ok_or(Unshared::BROKEN)?,
                raw => return Err(Unshared::of(raw)),
            };
            if files.iter().any(|f| f["id"] == id.as_str()) {
                return Err(Unshared::BROKEN);
            }
            match self.api.put_bytes(&url, attachment.data.clone()).await {
                Raw::Ok(_) => {}
                raw => return Err(Unshared::of(&raw)),
            }
            files.push(json!({"id": id, "title": attachment.name}));
        }
        Ok(files)
    }

    /// Nothing reached the channel. A text goes on its own and says a file is missing; a file alone is tried again,
    /// or, when Slack refuses it (a missing `files:write` scope, say), gives way to that line.
    async fn unshared(
        &self,
        token: &str,
        channel: &str,
        thread: Option<&str>,
        key: &DeliveryKey,
        body: &ReplyBody,
        why: Unshared,
    ) -> Delivery {
        match why {
            Unshared::Trouble {
                reason,
                retry_after,
            } if body.text.is_none() => {
                return Delivery::NotSent {
                    reason,
                    retry_after,
                };
            }
            Unshared::Trouble { .. } => {
                tracing::warn!(
                    "a Slack file upload did not go through; posting the text without it"
                );
            }
            Unshared::Refused(code) => {
                tracing::warn!(code, "Slack refused a file upload; going on without it");
            }
        }
        let note = self.creds.host().copy.say(FILE_MISSING);
        match &body.text {
            Some(text) => {
                let body = ReplyBody {
                    text: Some(format!("{text}\n\n{note}")),
                    ..ReplyBody::default()
                };
                self.post(token, channel, thread, &body).await
            }
            None => self.tell_once(token, channel, thread, key, note).await,
        }
    }

    /// Each picture is a body of its own, so a run whose files are all refused is told once.
    async fn tell_once(
        &self,
        token: &str,
        channel: &str,
        thread: Option<&str>,
        key: &DeliveryKey,
        note: &str,
    ) -> Delivery {
        let told = self
            .uploads
            .told
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(profile, run, _)| *profile == key.profile && *run == key.run)
            .map(|(_, _, receipt)| receipt.clone());
        if let Some(receipt) = told {
            return Delivery::Sent { receipt };
        }
        let body = ReplyBody {
            text: Some(note.to_owned()),
            ..ReplyBody::default()
        };
        let delivery = self.post(token, channel, thread, &body).await;
        if let Delivery::Sent { receipt } = &delivery {
            let mut told = self.uploads.told.lock().unwrap_or_else(|e| e.into_inner());
            if told.len() == MAX_TOLD {
                told.pop_front();
            }
            told.push_back((key.profile.clone(), key.run.clone(), receipt.clone()));
        }
        delivery
    }
}
