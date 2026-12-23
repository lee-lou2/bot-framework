//! User schedule listing (with what else is due when) and atomic tool-triggered follow-up scheduling
//! (`finish_with_wake`, capped at `MAX_WAKE_DEPTH`).

use crate::{
    audit::{self, OwnedEntry},
    calls::{fence, lock_call, lock_root_shared, phase_of},
    codec::*,
    db::{R, Store, Tx, ms_to_time},
    user_schedule::{
        New, Origin, Timed, done_entry, insert, instruction_ok, lock_owner, origin_of, summary_of,
        timed, within_limit,
    },
};
use bot_core::{
    command::JsonPayload, id::*, ledger::CallPhase, port::Error, schedule::*, text::preview,
};
use serde_json::{Value, json};
use sqlx::Row;

/// Up to three of the owner's active schedules due when the new one is, so the model can say so instead of quietly
/// doubling a reminder. An instruction shows under the list's rule, and only if it brings no new private read.
pub(crate) async fn same_time(
    tx: &mut Tx<'_>,
    profile: &str,
    origin: &Origin,
    new: &Timed,
) -> R<Vec<Value>> {
    let rows = sqlx::query(
        "select id, cron, instruction, origin_private_read,
                ($3 or (origin_binding = $4 and origin_kind = $5 and origin_id = $6
                        and origin_thread is not distinct from $7)) as shown
         from bot_user_schedules
         where profile = $1 and owner = $2 and state = 'active'
           and (next_ms / 60000 = $8 / 60000 or (cron = $9 and timezone = $10))
         order by id limit 3",
    )
    .bind(profile)
    .bind(&origin.principal)
    .bind(matches!(origin.kind.as_str(), "direct" | "cli"))
    .bind(&origin.binding)
    .bind(&origin.kind)
    .bind(&origin.conv_id)
    .bind(&origin.thread)
    .bind(new.at_ms)
    .bind(&new.cron)
    .bind(&new.timezone)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut item = json!({ "id": row.get::<String, _>("id") });
            if let Some(cron) = row.get::<Option<String>, _>("cron") {
                item["cron"] = cron.into();
            }
            if !row.get::<bool, _>("shown") {
                item["elsewhere"] = true.into();
            } else if origin.tainted || !row.get::<bool, _>("origin_private_read") {
                item["task"] = preview(row.get("instruction"), TASK_PREVIEW_CHARS).into();
            }
            item
        })
        .collect())
}

impl Store {
    pub(crate) async fn schedule_list(
        &self,
        at: &Attempt,
        checked: &Revision,
    ) -> R<Vec<ScheduleSummary>> {
        ids_ok(&[&checked.0])?;
        let (mut tx, me) = crate::memory::begin_read(self, at).await?;
        let active: Option<String> =
            sqlx::query_scalar("select revision from bot_active_profiles where profile = $1")
                .bind(&at.profile.0)
                .fetch_optional(&mut *tx)
                .await?;
        if active.as_deref() != Some(checked.0.as_str()) {
            return Err(Error::Stale.into());
        }
        // Instructions may name private things, so only the owner's DM or CLI and the creating conversation see them.
        let rows = sqlx::query(
            "select id, at_ms, cron, timezone, quiet, next_ms, instruction, origin_private_read,
                    ($4 or (origin_binding = $5 and origin_kind = $6 and origin_id = $7
                            and origin_thread is not distinct from $8)) as shown
             from bot_user_schedules
             where profile = $1 and owner = $2 and state = 'active' order by id limit $3",
        )
        .bind(&at.profile.0)
        .bind(me.get::<String, _>("principal"))
        .bind(MAX_ACTIVE_PER_OWNER as i64)
        .bind(matches!(me.get::<&str, _>("conv_kind"), "direct" | "cli"))
        .bind(me.get::<String, _>("binding"))
        .bind(me.get::<String, _>("conv_kind"))
        .bind(me.get::<String, _>("conv_id"))
        .bind(me.get::<Option<String>, _>("thread"))
        .fetch_all(&mut *tx)
        .await?;
        let mut private = false;
        let list = rows
            .iter()
            .map(|row| {
                let mut item = summary_of(row)?;
                item.next = row.get::<Option<i64>, _>("next_ms").map(ms_to_time);
                if row.get("shown") {
                    private |= row.get::<bool, _>("origin_private_read");
                    item.task = Some(row.get("instruction"));
                }
                Ok(item)
            })
            .collect::<R<Vec<_>>>()?;
        // An instruction written after a private read carries that into this run.
        if private {
            crate::memory::flag_private(&mut tx, at, &me.get::<String, _>("root")).await?;
        }
        tx.commit().await?;
        Ok(list)
    }

    pub(crate) async fn schedule_wake(
        &self,
        at: &Attempt,
        call: &CallId,
        checked: &Revision,
        result: JsonPayload,
        wake: Wake,
    ) -> R<ScheduleId> {
        ids_ok(&[&call.0, &checked.0])?;
        instruction_ok(&wake.instruction)?;
        let (_, result_text) = canonical(&result)?;
        let mut tx = self.begin_authorized().await?;
        crate::active::guard_active(&mut tx, &at.profile.0, checked).await?;
        let shared_flag = lock_root_shared(&mut tx, at).await?;
        let run = fence(&mut tx, at).await?;
        let row = lock_call(&mut tx, at, call).await?;
        match phase_of(&row)? {
            CallPhase::Started { generation, .. } if generation.0 <= at.generation.0 => {}
            CallPhase::Done(_) => {
                // Idempotent replay of a completed wake call returns the schedule it created.
                let existing: Option<String> = sqlx::query_scalar(
                    "select id from bot_user_schedules where profile = $1 and origin_run = $2 and origin_call = $3",
                )
                .bind(&at.profile.0)
                .bind(&at.run.0)
                .bind(&call.0)
                .fetch_optional(&mut *tx)
                .await?;
                tx.rollback().await?;
                return existing.map(ScheduleId).ok_or(Error::Conflict.into());
            }
            _ => return Err(Error::Conflict.into()),
        }
        let origin = origin_of(&mut tx, at, &run, shared_flag).await?;
        let depth = origin.depth + 1;
        if depth > i16::from(MAX_WAKE_DEPTH) {
            return Err(Error::Denied.into());
        }
        let now: i64 = sqlx::query_scalar("select bot_now_ms()")
            .fetch_one(&mut *tx)
            .await?;
        let timed = timed(&Timing::At(wake.at), now)?;
        lock_owner(&mut tx, &at.profile.0, &origin.principal).await?;
        // Close any active follow-up wake with identical target and instruction so repeated checks do not fork parallel chains.
        sqlx::query(
            "update bot_user_schedules
             set state = 'closed', close_reason = 'superseded', next_ms = null, updated_ms = $9
             where profile = $1 and owner = $2 and agent = $3
               and origin_binding = $4 and origin_kind = $5 and origin_id = $6
               and origin_thread is not distinct from $7
               and fire_origin = 'wake' and state = 'active'
               and instruction = $8",
        )
        .bind(&at.profile.0)
        .bind(&origin.principal)
        .bind(&origin.agent)
        .bind(&origin.binding)
        .bind(&origin.kind)
        .bind(&origin.conv_id)
        .bind(origin.thread.as_deref())
        .bind(&wake.instruction)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        within_limit(&mut tx, &at.profile.0, &origin.principal).await?;
        let id = insert(
            &mut tx,
            &at.profile.0,
            &New {
                origin: &origin,
                fire_origin: bot_core::state::RunOrigin::Wake,
                call: (&at.run.0, &call.0),
                destination: None,
                timed,
                instruction: &wake.instruction,
                quiet: wake.quiet,
                depth,
                now,
            },
        )
        .await?;
        sqlx::query(
            "update bot_calls set state = 'done', result = $4, finished_ms = bot_now_ms(), updated_ms = bot_now_ms()
             where profile = $1 and run = $2 and call = $3",
        )
        .bind(&at.profile.0)
        .bind(&at.run.0)
        .bind(&call.0)
        .bind(&result_text)
        .execute(&mut *tx)
        .await?;
        let hash = to32(row.get("args_sha256"))?;
        audit::append_many(
            &mut tx,
            &[
                OwnedEntry::new(&at.profile.0, &origin.principal, "schedule.wake", &id, "at"),
                done_entry(&at.profile.0, &origin.principal, &call.0, hash),
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(ScheduleId(id))
    }
}
