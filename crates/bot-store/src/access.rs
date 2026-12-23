//! Access rows, their history, and knocks. Changes are serialized per profile by the `bot_access_state` row and audited
//! in the same transaction.

use crate::{
    audit::{self, Entry},
    codec::ids_ok,
    db::{R, Store, Tx},
};
use bot_core::{
    access::{Change, Edit, KNOCK_DAYS, Knock, Level, MAX_KNOCKS, Person, Rows},
    id::{PrincipalId, ProfileId},
    port::Error,
};
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

fn level(text: &str) -> R<Level> {
    Level::parse(text).ok_or_else(|| Error::Invalid.into())
}

async fn person_of(tx: &mut Tx<'_>, profile: &str, principal: &str) -> R<Option<Person>> {
    let row = sqlx::query(
        "select name, roles from bot_access_people where profile = $1 and principal = $2",
    )
    .bind(profile)
    .bind(principal)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|row| Person {
        name: row.get("name"),
        roles: row
            .get::<Option<Vec<String>>, _>("roles")
            .map(|roles| roles.into_iter().collect()),
    }))
}

/// The person's rows as history stores them.
async fn snapshot_of(tx: &mut Tx<'_>, profile: &str, principal: &str) -> R<Value> {
    let person = person_of(tx, profile, principal).await?;
    let rows = sqlx::query(
        "select feature, level from bot_access_levels where profile = $1 and principal = $2",
    )
    .bind(profile)
    .bind(principal)
    .fetch_all(&mut **tx)
    .await?;
    let levels: BTreeMap<String, String> = rows
        .iter()
        .map(|row| (row.get("feature"), row.get("level")))
        .collect();
    Ok(json!({
        "person": person.map(|p| json!({"name": p.name, "roles": p.roles})),
        "levels": levels,
    }))
}

async fn put_person(tx: &mut Tx<'_>, profile: &str, principal: &str, person: &Person) -> R<()> {
    let roles: Option<Vec<&str>> = person
        .roles
        .as_ref()
        .map(|r| r.iter().map(String::as_str).collect());
    sqlx::query(
        "insert into bot_access_people (profile, principal, name, roles) values ($1, $2, $3, $4)
         on conflict (profile, principal)
         do update set name = excluded.name, roles = excluded.roles, updated_ms = bot_now_ms()",
    )
    .bind(profile)
    .bind(principal)
    .bind(&person.name)
    .bind(roles)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn drop_levels(tx: &mut Tx<'_>, profile: &str, principal: &str) -> R<()> {
    sqlx::query("delete from bot_access_levels where profile = $1 and principal = $2")
        .bind(profile)
        .bind(principal)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn apply(tx: &mut Tx<'_>, profile: &str, principal: &str, edit: &Edit) -> R<()> {
    match edit {
        Edit::Set { person, levels } => {
            if let Some(person) = person {
                put_person(tx, profile, principal, person).await?;
            }
            for (feature, level) in levels {
                ids_ok(&[feature])?;
                sqlx::query(
                    "insert into bot_access_levels (profile, principal, feature, level) values ($1, $2, $3, $4)
                     on conflict (profile, principal, feature)
                     do update set level = excluded.level, updated_ms = bot_now_ms()",
                )
                .bind(profile)
                .bind(principal)
                .bind(feature)
                .bind(level.as_str())
                .execute(&mut **tx)
                .await?;
            }
        }
        Edit::Block { name } => {
            let kept = person_of(tx, profile, principal)
                .await?
                .and_then(|p| p.name);
            let blocked = Person {
                name: name.clone().or(kept),
                roles: Some(BTreeSet::new()),
            };
            put_person(tx, profile, principal, &blocked).await?;
            drop_levels(tx, profile, principal).await?;
        }
        Edit::Remove => {
            sqlx::query("delete from bot_access_people where profile = $1 and principal = $2")
                .bind(profile)
                .bind(principal)
                .execute(&mut **tx)
                .await?;
            drop_levels(tx, profile, principal).await?;
        }
    }
    Ok(())
}

impl Store {
    pub(crate) async fn access_version_map(&self) -> R<BTreeMap<ProfileId, u64>> {
        let rows = sqlx::query("select profile, version from bot_access_state")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let version: i64 = row.get("version");
                (ProfileId(row.get("profile")), version.max(0) as u64)
            })
            .collect())
    }

    /// One consistent snapshot: the version always belongs to the rows read with it.
    pub(crate) async fn access_rows_of(&self, profile: &ProfileId) -> R<Rows> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("set transaction isolation level repeatable read read only")
            .execute(&mut *tx)
            .await?;
        let version: Option<i64> =
            sqlx::query_scalar("select version from bot_access_state where profile = $1")
                .bind(&profile.0)
                .fetch_optional(&mut *tx)
                .await?;
        let mut rows = Rows {
            version: version.unwrap_or(0).max(0) as u64,
            ..Rows::default()
        };
        for row in
            sqlx::query("select principal, name, roles from bot_access_people where profile = $1")
                .bind(&profile.0)
                .fetch_all(&mut *tx)
                .await?
        {
            rows.people.insert(
                PrincipalId(row.get("principal")),
                Person {
                    name: row.get("name"),
                    roles: row
                        .get::<Option<Vec<String>>, _>("roles")
                        .map(|r| r.into_iter().collect()),
                },
            );
        }
        for row in sqlx::query(
            "select principal, feature, level from bot_access_levels where profile = $1",
        )
        .bind(&profile.0)
        .fetch_all(&mut *tx)
        .await?
        {
            rows.levels
                .entry(PrincipalId(row.get("principal")))
                .or_default()
                .insert(row.get("feature"), level(row.get::<&str, _>("level"))?);
        }
        tx.commit().await?;
        Ok(rows)
    }

    pub(crate) async fn access_change(&self, change: &Change) -> R<()> {
        let (profile, principal) = (change.profile.0.as_str(), change.principal.0.as_str());
        ids_ok(&[profile, principal, &change.actor])?;
        let mut tx = self.begin_authorized().await?;
        sqlx::query(
            "insert into bot_access_state (profile, version) values ($1, 0) on conflict do nothing",
        )
        .bind(profile)
        .execute(&mut *tx)
        .await?;
        let version: i64 = sqlx::query_scalar(
            "select version from bot_access_state where profile = $1 for update",
        )
        .bind(profile)
        .fetch_one(&mut *tx)
        .await?;
        if version.max(0) as u64 != change.expected {
            return Err(Error::Conflict.into());
        }
        let before = snapshot_of(&mut tx, profile, principal).await?;
        apply(&mut tx, profile, principal, &change.edit).await?;
        let after = snapshot_of(&mut tx, profile, principal).await?;
        sqlx::query("update bot_access_state set version = version + 1 where profile = $1")
            .bind(profile)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "insert into bot_access_history (profile, principal, actor, action, before, after)
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(profile)
        .bind(principal)
        .bind(&change.actor)
        .bind(change.action.code())
        .bind(before)
        .bind(after)
        .execute(&mut *tx)
        .await?;
        audit::append(
            &mut tx,
            profile,
            &Entry::new(&change.actor, change.action.code(), principal, "ok"),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn knock_record(
        &self,
        profile: &ProfileId,
        principal: &PrincipalId,
        name: Option<&str>,
    ) -> R<()> {
        ids_ok(&[&profile.0, &principal.0])?;
        let name = name.and_then(bot_core::identity::display_name);
        let mut tx = self.begin_authorized().await?;
        sqlx::query(
            "insert into bot_access_knocks (profile, principal, name) values ($1, $2, $3)
             on conflict (profile, principal) do update set
                 name = coalesce(excluded.name, bot_access_knocks.name),
                 last_seen_ms = bot_now_ms(),
                 count = bot_access_knocks.count + 1",
        )
        .bind(&profile.0)
        .bind(&principal.0)
        .bind(name)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "delete from bot_access_knocks where profile = $1 and (
                 last_seen_ms < bot_now_ms() - $2
                 or principal in (select principal from bot_access_knocks where profile = $1
                                  order by last_seen_ms desc, principal offset $3))",
        )
        .bind(&profile.0)
        .bind(KNOCK_DAYS * 24 * 3600 * 1000)
        .bind(MAX_KNOCKS as i64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn knocks_of(&self, profile: &ProfileId) -> R<Vec<Knock>> {
        let rows = sqlx::query(
            "select principal, name, last_seen_ms, count from bot_access_knocks
             where profile = $1 and last_seen_ms >= bot_now_ms() - $2
             order by last_seen_ms desc, principal limit $3",
        )
        .bind(&profile.0)
        .bind(KNOCK_DAYS * 24 * 3600 * 1000)
        .bind(MAX_KNOCKS as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let count: i64 = row.get("count");
                Knock {
                    principal: PrincipalId(row.get("principal")),
                    name: row.get("name"),
                    last_seen_ms: row.get("last_seen_ms"),
                    count: count.max(0) as u64,
                }
            })
            .collect())
    }
}
