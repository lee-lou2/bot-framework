//! What the model is told when an approval stops a call: declined and lapsed cards are not a mere block.

use super::fakes::*;
use crate::model::CallEnd;
use crate::model::DEFAULT_RESULT_CHARS;
use crate::model::api::wire::result_text;
use crate::worker::Outcome;
use bot_core::{ledger::ApprovalEnd, port::Error};

#[tokio::test]
async fn a_declined_or_lapsed_approval_is_told_apart_from_a_block() {
    let failed = |word: &str| CallEnd::Failed(word.into());
    for (ended, end, told) in [
        (Some(ApprovalEnd::Rejected), failed("rejected"), "declined"),
        (Some(ApprovalEnd::Expired), failed("expired"), "expired"),
        (None, CallEnd::Denied, "Blocked"),
    ] {
        let model = ScriptedModel::new(vec![
            calls("Deleting now", &[("r1:0:0", "agenda.delete", "{}")]),
            say("ok"),
        ]);
        let r = rig(model.clone());
        r.broker.script(Err(Error::Denied));
        *lock(&r.ledger.ended) = ended;
        assert_eq!(r.worker.execute(agent_run("r1")).await, Outcome::Succeeded);
        let got = model.requests()[1].exchanges[0].calls[0].end.clone();
        assert_eq!(got, end);
        let text = result_text(&got, DEFAULT_RESULT_CHARS).0;
        assert!(
            text.contains(told) && text.contains("not executed"),
            "{text}"
        );
    }
}
