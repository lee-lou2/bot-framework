//! Slack event deduplication key validation across binding and profile reassignments.

use crate::{codec::*, db::R};
use bot_core::slack::SlackSource;

pub(crate) fn key_of(source: &SlackSource) -> R<String> {
    ids_ok(&[&source.team, &source.channel, &source.ts, &source.event_id])?;
    Ok(source.event_key())
}
