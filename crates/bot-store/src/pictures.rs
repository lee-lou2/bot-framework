//! Pictures tool results hand to the person: stored before their call is marked done, attached to the root run's
//! replies, and removed when that run ends.
//! Lock order: run -> call -> the tree's advisory lock (numbers and cap) -> audit head.

use crate::{
    calls::{fence_settle, lock_call, phase_of},
    codec::{MAX_DOC_BYTES, ids_ok},
    db::{R, Store, Tx},
    finish::{RunRow, has_attachments},
    replies,
};
use bot_core::{
    command::JsonPayload,
    id::{Attempt, CallId},
    ledger::CallPhase,
    pictures::{
        Held, MAX_CAPTION_UTF16, MAX_PER_RUN, Picture, PictureKind, attachment, unsent_note,
    },
    port::Error,
};
use serde_json::{Value, json};
use sqlx::Row;

/// Store-wide cap on the replies of one run.
pub(crate) const MAX_ANSWERS: usize = 16;
/// The gateway's cap on attachments in one reply.
const PER_BODY: usize = 8;
/// The gateway's cap on the characters of one reply's text.
const MAX_TEXT_CHARS: usize = 12_000;

/// Whether a conversation of this kind takes pushed replies, and so can carry pictures.
pub(crate) fn pushes(conv_kind: &str) -> bool {
    matches!(conv_kind, "direct" | "channel")
}

async fn lock_tree(tx: &mut Tx<'_>, profile: &str, root: &str) -> R<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("bot_pictures/{profile}/{root}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The tree's pictures in the order their calls finished.
pub(crate) async fn of_tree(tx: &mut Tx<'_>, profile: &str, root: &str) -> R<Vec<Picture>> {
    sqlx::query("select mime, data from bot_pictures where profile = $1 and root = $2 order by seq")
        .bind(profile)
        .bind(root)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|row| {
            let kind = PictureKind::from_mime(row.get("mime")).ok_or(Error::Invalid)?;
            Ok(Picture {
                kind,
                data: row.get("data"),
            })
        })
        .collect()
}

pub(crate) async fn count_of_tree(tx: &mut Tx<'_>, profile: &str, root: &str) -> R<usize> {
    let count: i64 =
        sqlx::query_scalar("select count(*) from bot_pictures where profile = $1 and root = $2")
            .bind(profile)
            .bind(root)
            .fetch_one(&mut **tx)
            .await?;
    Ok(count.max(0) as usize)
}

/// Drops what an ending run leaves behind: the whole tree's pictures when the root ends, those of a child and of the
/// runs it delegated to when the child ends without success.
pub(crate) async fn release(tx: &mut Tx<'_>, run: &RunRow, succeeded: bool) -> R<()> {
    let statement = match (&run.parent, succeeded) {
        (None, _) => "delete from bot_pictures where profile = $1 and root = $2",
        (Some(_), false) => {
            "with recursive branch as (
                 select id from bot_runs where profile = $1 and id = $2
                 union all
                 select r.id from bot_runs r join branch b on r.parent = b.id where r.profile = $1
             )
             delete from bot_pictures p using branch b where p.profile = $1 and p.run = b.id"
        }
        (Some(_), true) => return Ok(()),
    };
    sqlx::query(statement)
        .bind(&run.profile)
        .bind(&run.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn fits_caption(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| {
        v["text"]
            .as_str()
            .is_some_and(|text| text.encode_utf16().count() <= MAX_CAPTION_UTF16)
    })
}

fn body_of(items: &[Value]) -> R<String> {
    replies::answer(&JsonPayload(json!({ "attachments": items }).to_string()))
}

/// Puts a finished run's pictures into its reply bodies: a lone picture with nothing else attached shares the body of a
/// text short enough to be its caption; otherwise they follow the text in bodies that stay within the document and
/// answer limits.
pub(crate) fn attach(bodies: &mut Vec<String>, pictures: &[Picture]) -> R<()> {
    if bodies.is_empty() || pictures.is_empty() {
        return Ok(());
    }
    let items: Vec<Value> = pictures
        .iter()
        .enumerate()
        .map(|(at, picture)| attachment(at + 1, picture))
        .collect();
    if let [item] = items.as_slice()
        && let [text] = bodies.as_slice()
        && !has_attachments(text)
        && fits_caption(text)
    {
        let mut merged: Value = serde_json::from_str(text).map_err(|_| Error::Invalid)?;
        merged["attachments"] = json!([item]);
        let merged = merged.to_string();
        if merged.len() <= MAX_DOC_BYTES {
            bodies[0] = replies::answer(&JsonPayload(merged))?;
            return Ok(());
        }
    }
    // Greedy groups: each body holds as many pictures as the document and attachment limits allow.
    let mut groups: Vec<Vec<Value>> = Vec::new();
    let mut size = 0;
    for item in items {
        let weight = item.to_string().len() + 1;
        match groups.last_mut() {
            Some(group) if group.len() < PER_BODY && size + weight < MAX_DOC_BYTES - 64 => {
                size += weight;
                group.push(item);
            }
            _ => {
                size = weight;
                groups.push(vec![item]);
            }
        }
    }
    let room = MAX_ANSWERS.saturating_sub(bodies.len());
    let extra = groups
        .iter()
        .take(room)
        .map(|group| body_of(group))
        .collect::<R<Vec<_>>>()?;
    bodies.splice(1..1, extra);
    Ok(())
}

/// Appends `line` to the `text` of a result or reply, when it has one.
pub(crate) fn noted(document: &str, line: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(document).ok()?;
    let text = value.get("text")?.as_str()?;
    let text = format!("{text}\n\n{line}");
    value["text"] = Value::String(text);
    Some(value.to_string())
}

/// The reply set for another destination, saying that `count` pictures stayed behind. The line joins the first reply
/// unless that would make its text too long for the gateway, and then goes in a reply of its own.
pub(crate) fn note_answers(answers: &[JsonPayload], count: usize) -> Vec<JsonPayload> {
    let line = unsent_note(count);
    let short_enough = |document: &String| {
        serde_json::from_str::<Value>(document)
            .ok()
            .and_then(|v| v["text"].as_str().map(|text| text.chars().count()))
            .is_some_and(|chars| chars <= MAX_TEXT_CHARS)
    };
    let mut answers = answers.to_vec();
    let joined = answers
        .first()
        .and_then(|first| noted(&first.0, &line))
        .filter(short_enough);
    match joined {
        Some(first) => answers[0] = JsonPayload(first),
        None if answers.len() < MAX_ANSWERS => {
            answers.push(JsonPayload(json!({ "text": line }).to_string()));
        }
        None => {}
    }
    answers
}

impl Store {
    /// Stores a call's pictures before the call is marked done, replacing what an earlier try of it left.
    pub(crate) async fn picture_hold(
        &self,
        at: &Attempt,
        call: &CallId,
        pictures: Vec<Picture>,
    ) -> R<Held> {
        ids_ok(&[&call.0])?;
        let mut tx = self.pool.begin().await?;
        let run = fence_settle(&mut tx, at).await?;
        let row = lock_call(&mut tx, at, call).await?;
        if !matches!(phase_of(&row)?, CallPhase::Started { .. }) {
            return Err(Error::Conflict.into());
        }
        let (root, conv_kind): (String, String) =
            sqlx::query_as("select root, conv_kind from bot_runs where profile = $1 and id = $2")
                .bind(&run.profile)
                .bind(&run.id)
                .fetch_one(&mut *tx)
                .await?;
        lock_tree(&mut tx, &run.profile, &root).await?;
        sqlx::query(
            "delete from bot_pictures where profile = $1 and root = $2 and run = $3 and call = $4",
        )
        .bind(&run.profile)
        .bind(&root)
        .bind(&run.id)
        .bind(&call.0)
        .execute(&mut *tx)
        .await?;
        let before = count_of_tree(&mut tx, &run.profile, &root).await?;
        let kept = pictures.len().min(MAX_PER_RUN.saturating_sub(before));
        for (pos, picture) in pictures.into_iter().take(kept).enumerate() {
            sqlx::query(
                "insert into bot_pictures (profile, root, run, call, pos, mime, data)
                 values ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(&run.profile)
            .bind(&root)
            .bind(&run.id)
            .bind(&call.0)
            .bind(pos as i32)
            .bind(picture.kind.mime())
            .bind(picture.data)
            .execute(&mut *tx)
            .await?;
        }
        // A reply bound for another destination is approved as text only.
        let elsewhere: bool = sqlx::query_scalar(
            "select exists (select 1 from bot_deliveries where profile = $1 and run = $2)",
        )
        .bind(&run.profile)
        .bind(&root)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Held {
            first: before as u32 + 1,
            kept: kept as u32,
            shown: pushes(&conv_kind) && !elsewhere,
        })
    }

    /// Removes pictures whose root run is over, such as those a child settled after its tree was cancelled.
    pub(crate) async fn sweep_pictures(&self) -> R<()> {
        sqlx::query(
            "delete from bot_pictures p where not exists (
                 select 1 from bot_runs r
                 where r.profile = p.profile and r.id = p.root
                   and r.state in ('ready', 'leased', 'waiting', 'retry'))",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
