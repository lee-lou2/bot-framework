//! Keeps the built-ins over stored data away from a brief agent (`Snapshot::is_brief`), whatever it was offered.

use super::BrokerService;
use bot_core::{command::ToolCall, port::Error};

impl BrokerService {
    /// Refuses `req` when its run's agent is brief in the revision it started with or in the current one, so that
    /// tightening applies at once; nothing is recorded in the ledger.
    pub(super) async fn keep_from_brief(&self, req: &ToolCall) -> Result<(), Error> {
        let ctx = self.parts.ledger.context(req.attempt.clone()).await?;
        let catalog = &self.parts.catalog;
        let brief = [
            catalog.lookup(&req.attempt.profile, &ctx.work.revision),
            catalog.current(&req.attempt.profile),
        ]
        .into_iter()
        .flatten()
        .any(|snapshot| snapshot.is_brief(&ctx.agent));
        if !brief {
            return Ok(());
        }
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
