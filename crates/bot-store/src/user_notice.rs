//! Notices about user schedules in their origin conversation: closed for good (fixed text), or an occurrence that failed.

use crate::{
    codec::text_of,
    db::{R, Tx},
    finish::{RunRow, push_reply_into},
    replies,
};
use bot_core::{command::JsonPayload, schedule::FAILED_NOTICE, text::preview};
use sqlx::{Row, postgres::PgRow};

const TASK_CHARS: usize = 120;

/// Locks the schedule's immutable `origin_run` before locking the schedule row to keep `run -> schedule` lock order and serialize outbox `seq` assignment.
pub(crate) async fn lock_origin_run(tx: &mut Tx<'_>, profile: &str, schedule: &str) -> R<()> {
    let run: Option<String> = sqlx::query_scalar(
        "select origin_run from bot_user_schedules where profile = $1 and id = $2",
    )
    .bind(profile)
    .bind(schedule)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(run) = run {
        sqlx::query("select 1 from bot_runs where profile = $1 and id = $2 for update")
            .bind(profile)
            .bind(&run)
            .fetch_optional(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Enqueues a fixed notice to a push-capable origin conversation (`direct`/`channel`); caller must hold `lock_origin_run`.
pub(crate) async fn push_into(
    tx: &mut Tx<'_>,
    schedule: &PgRow,
    text: &str,
    audits: &mut Vec<crate::audit::OwnedEntry>,
) -> R<()> {
    let kind: String = schedule.get("origin_kind");
    if !matches!(kind.as_str(), "direct" | "channel") {
        return Ok(());
    }
    let body = replies::answer(&JsonPayload(
        serde_json::json!({ "text": text }).to_string(),
    ))?;
    let (profile, run): (String, String) = (schedule.get("profile"), schedule.get("origin_run"));
    let inserted: Option<(String, String)> = sqlx::query_as(
        "insert into bot_outbox (profile, run, seq, call, binding, principal, conv_kind, conv_id, thread, body, state, reason, transport)
         select $1, $2, n.seq, 'reply:' || $2 || ':' || n.seq::text, $3, $4, $5, $6, $7, $8,
                case when coalesce(r.reply_transport, '') = '' then 'held' else 'pending' end,
                case when coalesce(r.reply_transport, '') = '' then 'missing_transport' else null end,
                coalesce(r.reply_transport, '')
         from bot_runs r, lateral (select coalesce(max(o.seq) + 1, 0) as seq from bot_outbox o where o.profile = $1 and o.run = $2) n
         where r.profile = $1 and r.id = $2
         returning call, state",
    )
    .bind(&profile)
    .bind(&run)
    .bind(schedule.get::<String, _>("origin_binding"))
    .bind(schedule.get::<String, _>("owner"))
    .bind(&kind)
    .bind(schedule.get::<String, _>("origin_id"))
    .bind(schedule.get::<Option<String>, _>("origin_thread"))
    .bind(body)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some((call, state)) = inserted
        && state == "held"
    {
        crate::finish::hold_missing_transport_into(tx, &profile, &run, &call, audits).await?;
    }
    Ok(())
}

/// Nobody watches what a schedule starts, so a failed occurrence is told where it would have answered: once, until one
/// of the schedule's occurrences ends well again.
pub(crate) async fn tell_failure(
    tx: &mut Tx<'_>,
    run: &RunRow,
    audits: &mut Vec<crate::audit::OwnedEntry>,
) -> R<()> {
    let task: Option<String> = sqlx::query_scalar(
        "select r.input from bot_user_occurrences o join bot_runs r on r.profile = o.profile and r.id = o.run
         where o.profile = $1 and o.run = $2 and 'dead' is distinct from (
             select p.state from bot_user_occurrences e join bot_runs p on p.profile = e.profile and p.id = e.run
             where e.profile = o.profile and e.schedule = o.schedule and e.at_ms < o.at_ms
             order by e.at_ms desc limit 1)",
    )
    .bind(&run.profile)
    .bind(&run.id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(task) = task else {
        return Ok(());
    };
    let text = format!("{FAILED_NOTICE}\n{}", preview(&text_of(&task), TASK_CHARS));
    let body = replies::answer(&JsonPayload(
        serde_json::json!({ "text": text }).to_string(),
    ))?;
    push_reply_into(tx, &run.profile, &run.id, &body, audits).await
}
