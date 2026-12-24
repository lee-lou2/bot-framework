//! Keeps the built-ins over stored data away from a brief agent (`Snapshot::is_brief`), whatever it was offered.

use super::BrokerService;
use bot_core::{command::ToolCall, id::Attempt, port::Error, state::RunContext};

impl BrokerService {
    /// The run, when its agent is brief in the revision it started with or in the current one, so that tightening
    /// applies at once.
    pub(super) async fn brief_run(&self, attempt: &Attempt) -> Result<Option<RunContext>, Error> {
        let ctx = self.parts.ledger.context(attempt.clone()).await?;
        let catalog = &self.parts.catalog;
        let brief = [
            catalog.lookup(&attempt.profile, &ctx.work.revision),
            catalog.current(&attempt.profile),
        ]
        .into_iter()
        .flatten()
        .any(|snapshot| snapshot.is_brief(&ctx.agent));
        Ok(brief.then_some(ctx))
    }

    /// Refuses `req` from a brief agent; nothing is recorded in the ledger.
    pub(super) async fn keep_from_brief(&self, req: &ToolCall) -> Result<(), Error> {
        let Some(ctx) = self.brief_run(&req.attempt).await? else {
            return Ok(());
        };
        let _ = self
            .note(
                &req.attempt.profile,
                &ctx.principal,
                "call.refuse",
                &req.tool,
                None,
                "brief_agent",
            )
            .await;
        Err(Error::Denied)
    }
}
