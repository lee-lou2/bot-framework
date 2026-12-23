//! In-memory `hold_pictures`: numbers and cap over the root run, replacing what an earlier try of the call held.

use super::*;
use bot_core::{
    pictures::{Held, MAX_PER_RUN, Picture},
    state::ConversationKind,
};

impl MemLedger {
    /// Held pictures with the run and call that made them, oldest first.
    pub fn pictures(&self) -> Vec<(RunId, CallId, Picture)> {
        self.peek(|i| i.pictures.clone())
    }

    pub(super) fn hold(
        &self,
        attempt: Attempt,
        call: CallId,
        pictures: Vec<Picture>,
    ) -> Reply<'_, Held> {
        self.with(move |i, _| {
            let entry = i.fence(&attempt)?;
            let root = entry.context.root.clone();
            let shown = matches!(
                entry.context.conversation.kind,
                ConversationKind::Direct | ConversationKind::Channel
            );
            i.pictures
                .retain(|(run, held, _)| !(*run == attempt.run && *held == call));
            let before = i
                .pictures
                .iter()
                .filter(|(run, ..)| i.runs.get(run).is_some_and(|r| r.context.root == root))
                .count();
            let kept = pictures.len().min(MAX_PER_RUN.saturating_sub(before));
            i.pictures.extend(
                pictures
                    .into_iter()
                    .take(kept)
                    .map(|picture| (attempt.run.clone(), call.clone(), picture)),
            );
            Ok(Held {
                first: before as u32 + 1,
                kept: kept as u32,
                shown,
            })
        })
    }
}
