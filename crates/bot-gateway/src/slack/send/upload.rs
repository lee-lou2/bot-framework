//! Three-step external file upload, and the text that still goes out when Slack refuses the files.

use super::{SlackSender, Step, UNKNOWN_ERRORS, step};
use crate::{
    delivery::Delivery,
    reply::{FILE_MISSING, ReplyBody},
    slack::{
        api::{Body, Raw},
        blocks::{md_to_mrkdwn, neutralize},
    },
};
use serde_json::{Value, json};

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
        body: &ReplyBody,
    ) -> Delivery {
        let mut files: Vec<Value> = Vec::new();
        for attachment in &body.attachments {
            let form = vec![
                ("filename", attachment.name.clone()),
                ("length", attachment.data.len().to_string()),
            ];
            let slot = self
                .creds
                .call("files.getUploadURLExternal", token, Body::Form(form))
                .await;
            let (url, id) = match slot {
                Raw::Ok(value) => match upload_slot(&value) {
                    Some(slot) => slot,
                    None => return Delivery::Rejected,
                },
                raw => match refused_code(&raw) {
                    Some(code) => {
                        return self
                            .without_files(token, channel, thread, body, &code)
                            .await;
                    }
                    None => match step(raw, |_| None) {
                        Step::Done(Delivery::Sent { .. }) | Step::Format => {
                            return Delivery::Rejected;
                        }
                        Step::Done(other) => return other,
                    },
                },
            };
            if files.iter().any(|f| f["id"] == id.as_str()) {
                return Delivery::Rejected;
            }
            match self.api.put_bytes(&url, attachment.data.clone()).await {
                Raw::Ok(_) => {}
                raw => match step(raw, |_| None) {
                    Step::Done(Delivery::Sent { .. }) | Step::Format => {
                        return Delivery::Rejected;
                    }
                    Step::Done(other) => return other,
                },
            }
            files.push(json!({"id": id, "title": attachment.name}));
        }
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
            return self
                .without_files(token, channel, thread, body, &code)
                .await;
        }
        match step(raw, |v| files_receipt(channel, v, &ids)) {
            Step::Done(delivery) => delivery,
            Step::Format => Delivery::Rejected,
        }
    }

    /// Nothing was shared (a missing `files:write` scope, say), so the text goes on its own and says a file is missing.
    async fn without_files(
        &self,
        token: &str,
        channel: &str,
        thread: Option<&str>,
        body: &ReplyBody,
        code: &str,
    ) -> Delivery {
        let Some(text) = &body.text else {
            return Delivery::Rejected;
        };
        tracing::warn!(
            code,
            "Slack refused a file upload; posting the text without it"
        );
        let note = self.creds.host().copy.say(FILE_MISSING);
        let body = ReplyBody {
            text: Some(format!("{text}\n\n{note}")),
            ..ReplyBody::default()
        };
        self.post(token, channel, thread, &body).await
    }
}
