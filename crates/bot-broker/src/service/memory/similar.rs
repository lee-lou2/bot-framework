//! The saved date every memory line carries, and what `memory.save` shows beside its receipt: the requester's private
//! notes like the one just saved, so a stale one can be replaced.

use super::super::BrokerService;
use bot_core::{
    id::{Attempt, MemoryId},
    memory::{MAX_MEMORY_QUERY_BYTES, MemoryEmbedding, MemoryQuery},
    state::Visibility,
    text::preview,
};
use chrono::{DateTime, Datelike, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};
use std::time::SystemTime;

const SHOWN: usize = 3;
const PREVIEW_CHARS: usize = 120;

/// `11-24` for this year, `2025-12-29` otherwise, on the profile's clock.
pub(super) fn saved_date(at: SystemTime, now: SystemTime, zone: &str) -> String {
    let tz: Tz = zone.parse().unwrap_or(chrono_tz::UTC);
    let [at, now] = [at, now].map(|t| DateTime::<Utc>::from(t).with_timezone(&tz));
    let format = if at.year() == now.year() {
        "%m-%d"
    } else {
        "%Y-%m-%d"
    };
    at.format(format).to_string()
}

impl BrokerService {
    /// Up to three, ranked as `memory.search` ranks them, without the note just saved. Only private ones: those are
    /// what the requester can replace. A failed search costs only this hint.
    pub(super) async fn similar_memories(
        &self,
        attempt: &Attempt,
        text: &str,
        embedding: Option<MemoryEmbedding>,
        saved: &MemoryId,
        zone: &str,
    ) -> Vec<Value> {
        let mut end = text.len().min(MAX_MEMORY_QUERY_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let query = MemoryQuery {
            text: text[..end].to_owned(),
            embedding,
            limit: 10,
        };
        let Ok(hits) = self
            .parts
            .memory
            .search_hybrid(attempt.clone(), query)
            .await
        else {
            return Vec::new();
        };
        let now = self.parts.clock.now();
        hits.into_iter()
            .filter(|h| h.visibility == Visibility::Private && h.id != *saved)
            .take(SHOWN)
            .map(|h| {
                json!({
                    "id": h.id.0,
                    "saved": saved_date(h.saved, now, zone),
                    "text": preview(&h.text, PREVIEW_CHARS),
                })
            })
            .collect()
    }
}
