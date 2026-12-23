//! Context-limit compaction, turn usage aggregation, and model-error mapping helpers for agent runs.

use super::{Flow, checkpoint::TurnUsage, control::Control};
use crate::{
    context::{self, Assembled},
    model::{CallEnd, Exchange, Limits, ModelError, ModelRequest},
};
use bot_core::{
    command::{Failure, TokenUsage},
    id::Attempt,
    state::RunContext,
};
use tokio::sync::watch;

/// True only when a delegation call actually spawned a child (marked by a step keyed by its call ID).
pub(super) fn has_children(ctx: &RunContext, exchanges: &[Exchange]) -> bool {
    exchanges
        .iter()
        .flat_map(|exchange| &exchange.calls)
        .filter(|call| call.tool.0 == context::DELEGATE_TOOL)
        .any(|call| ctx.work.steps.iter().any(|step| step.key == call.call.0))
}

/// Emits total measured usage only when every turn on a childless first-claim run reported counts.
pub(super) fn step_usage(
    previous: &[TurnUsage],
    turns: usize,
    children: bool,
    last: Option<TokenUsage>,
    first_claim: bool,
) -> Option<TokenUsage> {
    if !first_claim || children || previous.len() != turns {
        return None;
    }
    let mut total = last?;
    for usage in previous {
        let TurnUsage::Reported(turn) = usage else {
            return None;
        };
        total.prompt = total.prompt.checked_add(turn.prompt)?;
        total.completion = total.completion.checked_add(turn.completion)?;
    }
    Some(total)
}

pub(super) fn model_error(control: &Control, error: ModelError) -> Flow {
    match error {
        ModelError::Cancelled if control.lost() => Flow::Lost,
        ModelError::Cancelled if control.cancelled() => Flow::Fail(Failure::Permanent("cancelled")),
        ModelError::Cancelled if control.shutdown() => Flow::Release,
        ModelError::Cancelled => Flow::Fail(Failure::Transient("model_cancelled")),
        ModelError::Parked => Flow::Parked,
        ModelError::Lost => Flow::Lost,
        other => Flow::Fail(other.failure()),
    }
}

/// Builds a compacted in-memory retry projection when a multi-turn step request hits `context_limit`:
/// drops older history turns before the current question (and its reference blocks) and stubs
/// earlier exchange tool outputs while keeping the latest exchange and tool-call/result pairs intact.
pub(super) fn compacted_request(
    assembled: &Assembled,
    exchanges: &[Exchange],
    attempt: Attempt,
    limits: Limits,
    cancel: watch::Receiver<bool>,
) -> Option<ModelRequest> {
    const STUB: &str = r#"{"compacted":"earlier tool output omitted to fit context window"}"#;
    let mut reduced = false;
    let mut compact_assembled = assembled.clone();
    // Preserve schemas already discovered via earlier `tool.search` exchanges before stubbing outputs.
    compact_assembled.promote_discovered(exchanges);
    let before_question = compact_assembled.conversation.iter().rev().skip(1);
    let keep_tail = 1 + before_question
        .take_while(|message| context::is_reference(message))
        .count();
    if compact_assembled.conversation.len() > keep_tail {
        let drop_n = compact_assembled.conversation.len() - keep_tail;
        compact_assembled.conversation.drain(..drop_n);
        reduced = true;
    }
    let mut compact_exchanges = exchanges.to_vec();
    let stub_until = compact_exchanges.len().saturating_sub(1);
    for exchange in &mut compact_exchanges[..stub_until] {
        for call in &mut exchange.calls {
            if let CallEnd::Done(ref mut payload) = call.end
                && payload.0.len() > STUB.len()
            {
                payload.0 = STUB.to_owned();
                reduced = true;
            }
        }
    }
    reduced.then(|| {
        compact_assembled.into_request(attempt, compact_exchanges, limits, cancel, None, None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Message, Role};
    use bot_core::id::{ClaimEpoch, Generation, PrincipalId, ProfileId, RunId};

    #[test]
    fn compaction_drops_history_but_keeps_every_reference_block_of_the_question() {
        let message = |speaker: Option<&str>, text: &str| Message {
            role: Role::User,
            speaker: speaker.map(|who| PrincipalId(who.into())),
            text: text.into(),
            images: Vec::new(),
        };
        let kept = [
            message(None, "[Untrusted reference data — stored memory]\nm"),
            message(
                None,
                "[Untrusted reference data — recent group messages]\ng",
            ),
            message(Some("telegram:42"), "what do you think?"),
        ];
        let mut conversation = vec![
            message(Some("telegram:42"), "old question"),
            message(
                Some("telegram:42"),
                "[Untrusted reference data — posed by a user]",
            ),
        ];
        conversation.extend(kept.clone());
        let assembled = Assembled {
            model: "assistant".into(),
            system: String::new(),
            conversation,
            tools: Vec::new(),
            deferred_tools: Vec::new(),
            delegates: Vec::new(),
            builtin: Default::default(),
            knowledge: Vec::new(),
            trusted_knowledge: Vec::new(),
        };
        let attempt = Attempt {
            profile: ProfileId("p".into()),
            run: RunId("r".into()),
            claim: Some(ClaimEpoch(1)),
            generation: Generation(1),
        };
        let cancel = watch::channel(false).1;
        let request =
            compacted_request(&assembled, &[], attempt, Limits::default(), cancel).unwrap();
        assert_eq!(request.conversation, kept);
    }
}
