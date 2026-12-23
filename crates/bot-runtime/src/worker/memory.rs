//! Worker memory recall (batched backfill + query sanitization) and post-turn System One auto-capture.

use super::Worker;
use crate::context;
use bot_core::{
    command::MemoryHit,
    id::{Attempt, Revision},
    memory::{
        Embedder, MAX_MEMORY_QUERY_BYTES, MemoryCandidate, MemoryDecision, MemoryQuery, MemorySave,
    },
    port::Error,
    state::{ConversationKind, RunContext, RunOrigin, Visibility},
};

/// Strips null bytes and bounds a memory recall query to `MAX_MEMORY_QUERY_BYTES` on UTF-8 boundaries.
/// A long message usually ends with what it asks, so both ends survive.
pub(crate) fn sanitize_query(raw: &str) -> String {
    let cleaned = if raw.contains('\0') {
        std::borrow::Cow::Owned(raw.replace('\0', " "))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    if cleaned.len() <= MAX_MEMORY_QUERY_BYTES {
        return cleaned.into_owned();
    }
    let mut head = MAX_MEMORY_QUERY_BYTES / 2 - 1;
    while !cleaned.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = cleaned.len() - MAX_MEMORY_QUERY_BYTES / 2;
    while !cleaned.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{} {}", &cleaned[..head], &cleaned[tail..])
}

impl Worker {
    /// Ranks memory against the question by words, plus embeddings when configured (lazily backfilling a bounded batch of rows first).
    pub(super) async fn recall_memory(
        &self,
        attempt: &Attempt,
        raw_query: String,
    ) -> Result<Vec<MemoryHit>, Error> {
        let query = sanitize_query(&raw_query);
        // A request without words (an image alone) asks for no particular note.
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let embedding = match &self.embedder {
            Some(embedder) => {
                self.backfill_embeddings(attempt, embedder.as_ref()).await?;
                match embedder.embed(&attempt.profile, &query).await {
                    Ok(emb) => emb,
                    Err(Error::Stale) => return Err(Error::Stale),
                    Err(_) => None,
                }
            }
            None => None,
        };
        self.deps
            .memory
            .search_hybrid(
                attempt.clone(),
                MemoryQuery {
                    text: query,
                    embedding,
                    limit: context::MAX_MEMORY_ITEMS as u32,
                },
            )
            .await
    }

    async fn backfill_embeddings(
        &self,
        attempt: &Attempt,
        embedder: &dyn Embedder,
    ) -> Result<(), Error> {
        let Ok(pending) = self
            .deps
            .memory
            .unembedded(
                attempt.profile.clone(),
                embedder.model().to_owned(),
                embedder.dimensions(),
                16,
            )
            .await
        else {
            return Ok(());
        };
        if pending.is_empty() {
            return Ok(());
        }
        let bodies: Vec<&str> = pending.iter().map(|item| item.body.as_str()).collect();
        match embedder.embed_batch(&attempt.profile, &bodies).await {
            Ok(embeddings) => {
                for (item, maybe) in pending.into_iter().zip(embeddings) {
                    if let Some(emb) = maybe {
                        let _ = self
                            .deps
                            .memory
                            .store_embedding(
                                attempt.profile.clone(),
                                item.id,
                                item.body_sha256,
                                emb,
                            )
                            .await;
                    }
                }
                Ok(())
            }
            Err(Error::Stale) => Err(Error::Stale),
            Err(_) => Ok(()),
        }
    }

    /// Runs post-turn System One classification strictly after `Flow::Done` so failed, cancelled,
    /// or approval-parked turns never send user input or private memories to external judge APIs.
    pub(super) async fn auto_capture_memory(
        &self,
        ctx: &RunContext,
        checked_revision: &Revision,
        query: &str,
        recalled: &[MemoryHit],
    ) {
        let Some(judge) = &self.memory_judge else {
            return;
        };
        if ctx.root != ctx.attempt.run
            || ctx.origin != RunOrigin::Message
            || !ctx.principal.is_human()
            || !matches!(
                ctx.conversation.kind,
                ConversationKind::Direct | ConversationKind::Cli
            )
            || context::is_chat(ctx)
            || query.trim().is_empty()
        {
            return;
        }
        let candidates: Vec<MemoryCandidate> = recalled
            .iter()
            .filter(|h| h.visibility == Visibility::Private)
            .take(8)
            .map(|h| MemoryCandidate {
                id: h.id.clone(),
                text: h.text.clone(),
            })
            .collect();
        let Ok(decision) = judge.judge(&ctx.attempt.profile, query, &candidates).await else {
            return;
        };
        match decision {
            MemoryDecision::None => {}
            MemoryDecision::Forget(id) => {
                let _ = self
                    .deps
                    .memory
                    .auto_forget(ctx.attempt.clone(), checked_revision.clone(), id)
                    .await;
            }
            MemoryDecision::Save { items, supersedes } => {
                let embeddings = match &self.embedder {
                    Some(emb) if !items.is_empty() => {
                        let refs: Vec<&str> = items.iter().map(|it| it.text.as_str()).collect();
                        emb.embed_batch(&ctx.attempt.profile, &refs)
                            .await
                            .unwrap_or_else(|_| vec![None; items.len()])
                    }
                    _ => vec![None; items.len()],
                };
                let mut pending_supersede = supersedes;
                for (item, embedding) in items.into_iter().zip(embeddings) {
                    let spec = MemorySave {
                        text: item.text,
                        kind: item.kind,
                        supersedes: pending_supersede.take(),
                        embedding,
                    };
                    let _ = self
                        .deps
                        .memory
                        .auto_save(ctx.attempt.clone(), checked_revision.clone(), spec)
                        .await;
                }
            }
        }
    }
}
