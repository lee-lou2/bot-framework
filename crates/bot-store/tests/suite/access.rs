use crate::support::*;
use bot_core::{
    access::{AccessStore, Action, Change, Edit, Level, Person, Rows},
    id::*,
    port::{AuditLog, Error},
};
use std::collections::{BTreeMap, BTreeSet};

fn profile() -> ProfileId {
    ProfileId("personal".into())
}

fn who(id: &str) -> PrincipalId {
    PrincipalId(id.into())
}

fn person(name: Option<&str>, roles: Option<&[&str]>) -> Person {
    Person {
        name: name.map(str::to_owned),
        roles: roles.map(|r| r.iter().map(|x| (*x).to_owned()).collect::<BTreeSet<_>>()),
    }
}

fn levels(pairs: &[(&str, Level)]) -> BTreeMap<String, Level> {
    pairs.iter().map(|(f, l)| ((*f).to_owned(), *l)).collect()
}

fn change(expected: u64, principal: &str, action: Action, edit: Edit) -> Change {
    Change {
        profile: profile(),
        expected,
        actor: "telegram:1".into(),
        principal: who(principal),
        action,
        edit,
    }
}

fn set(name: Option<&str>, roles: Option<&[&str]>, chosen: &[(&str, Level)]) -> Edit {
    Edit::Set {
        person: Some(person(name, roles)),
        levels: levels(chosen),
    }
}

#[tokio::test]
async fn a_change_is_versioned_kept_in_history_and_audited() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    assert_eq!(db.store.access_versions().await.unwrap(), BTreeMap::new());
    assert_eq!(db.store.access_rows(&profile()).await.unwrap().version, 0);
    let edit = set(Some("Nine"), Some(&["guest"]), &[("browser", Level::Write)]);
    db.store
        .change_access(change(0, "telegram:9", Action::Grant, edit))
        .await
        .unwrap();
    let rows = db.store.access_rows(&profile()).await.unwrap();
    assert_eq!(rows.version, 1);
    assert_eq!(
        rows.people[&who("telegram:9")],
        person(Some("Nine"), Some(&["guest"]))
    );
    assert_eq!(
        rows.levels[&who("telegram:9")],
        levels(&[("browser", Level::Write)])
    );
    assert_eq!(
        db.store.access_versions().await.unwrap(),
        BTreeMap::from([(profile(), 1)])
    );
    let history: String = db
        .scalar(
            "select actor || '|' || action || '|' || principal || '|' || before::text || '|' || after::text
             from bot_access_history",
        )
        .await;
    assert!(
        history.starts_with("telegram:1|access.grant|telegram:9|"),
        "{history}"
    );
    assert!(history.contains(r#""person": null"#), "{history}");
    assert!(history.contains(r#""browser": "write""#), "{history}");
    let audit: String = db
        .scalar("select actor || '|' || action || '|' || target || '|' || verdict from bot_audit where action like 'access.%'")
        .await;
    assert_eq!(audit, "telegram:1|access.grant|telegram:9|ok");
    let report = db.store.verify().await.unwrap();
    assert_eq!(report.first_bad, None);
}

#[tokio::test]
async fn a_change_worked_out_from_older_rows_is_refused_whole() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.store
        .change_access(change(
            0,
            "telegram:9",
            Action::Grant,
            set(None, Some(&["guest"]), &[]),
        ))
        .await
        .unwrap();
    let late = change(
        0,
        "telegram:8",
        Action::Grant,
        set(None, Some(&["guest"]), &[("browser", Level::Read)]),
    );
    assert!(matches!(
        db.store.change_access(late).await,
        Err(Error::Conflict)
    ));
    let rows = db.store.access_rows(&profile()).await.unwrap();
    assert_eq!(rows.version, 1);
    assert_eq!(rows.people.len(), 1);
    assert!(rows.levels.is_empty());
    let history: i64 = db.scalar("select count(*) from bot_access_history").await;
    assert_eq!(history, 1);
}

#[tokio::test]
async fn concurrent_changes_from_the_same_rows_apply_once() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let peer = db.peer("other").await;
    let grant = |id: &str| change(0, id, Action::Grant, set(None, Some(&["guest"]), &[]));
    let (a, b) = tokio::join!(
        db.store.change_access(grant("telegram:8")),
        peer.change_access(grant("telegram:9")),
    );
    assert_eq!(u8::from(a.is_ok()) + u8::from(b.is_ok()), 1, "{a:?} {b:?}");
    assert_eq!(db.store.access_rows(&profile()).await.unwrap().version, 1);
}

#[tokio::test]
async fn blocking_keeps_the_name_and_removing_deletes_every_row() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let edit = set(Some("Two"), None, &[("browser", Level::Read)]);
    db.store
        .change_access(change(0, "telegram:2", Action::Grant, edit))
        .await
        .unwrap();
    db.store
        .change_access(change(
            1,
            "telegram:2",
            Action::Revoke,
            Edit::Block { name: None },
        ))
        .await
        .unwrap();
    let rows = db.store.access_rows(&profile()).await.unwrap();
    assert_eq!(
        rows.people[&who("telegram:2")],
        person(Some("Two"), Some(&[]))
    );
    assert!(rows.levels.is_empty());
    db.store
        .change_access(change(2, "telegram:2", Action::Revoke, Edit::Remove))
        .await
        .unwrap();
    let rows = db.store.access_rows(&profile()).await.unwrap();
    assert_eq!(rows.version, 3);
    assert!(rows.people.is_empty() && rows.levels.is_empty());
}

#[tokio::test]
async fn a_level_only_change_leaves_the_person_row_alone() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let edit = Edit::Set {
        person: None,
        levels: levels(&[("browser", Level::None)]),
    };
    db.store
        .change_access(change(0, "telegram:2", Action::Revoke, edit))
        .await
        .unwrap();
    let rows = db.store.access_rows(&profile()).await.unwrap();
    assert!(rows.people.is_empty());
    assert_eq!(
        rows.levels[&who("telegram:2")],
        levels(&[("browser", Level::None)])
    );
}

#[tokio::test]
async fn a_handle_pinned_to_an_old_active_set_changes_nothing() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let stale = db
        .store
        .for_activation(Revision("not-the-active-set".into()));
    let edit = set(None, Some(&["guest"]), &[]);
    assert!(matches!(
        stale
            .change_access(change(0, "telegram:9", Action::Grant, edit))
            .await,
        Err(Error::Stale)
    ));
    assert!(matches!(
        stale.record_knock(profile(), who("telegram:9"), None).await,
        Err(Error::Stale)
    ));
    assert_eq!(db.store.access_versions().await.unwrap(), BTreeMap::new());
}

#[tokio::test]
async fn knocks_are_counted_newest_first_and_stay_within_their_profile() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let knock = |id: &str, name: Option<&str>| {
        db.store
            .record_knock(profile(), who(id), name.map(str::to_owned))
    };
    knock("telegram:9", Some("Nine")).await.unwrap();
    knock("telegram:8", None).await.unwrap();
    // Knocks within one millisecond tie on principal; give the earlier one an earlier time.
    db.sql("update bot_access_knocks set last_seen_ms = last_seen_ms - 1000 where principal = 'telegram:8'")
        .await;
    knock("telegram:9", None).await.unwrap();
    db.store
        .record_knock(ProfileId("work".into()), who("telegram:7"), None)
        .await
        .unwrap();
    let seen = db.store.recent_knocks(&profile()).await.unwrap();
    let got: Vec<(&str, Option<&str>, u64)> = seen
        .iter()
        .map(|k| (k.principal.0.as_str(), k.name.as_deref(), k.count))
        .collect();
    assert_eq!(
        got,
        vec![("telegram:9", Some("Nine"), 2), ("telegram:8", None, 1)],
        "a later knock without a name keeps the name"
    );
    // A name is cleaned like every other self-chosen name.
    knock("telegram:6", Some("Eve]\n[Owner")).await.unwrap();
    let seen = db.store.recent_knocks(&profile()).await.unwrap();
    assert_eq!(seen[0].name.as_deref(), Some("Eve Owner"));
}

#[tokio::test]
async fn knocks_keep_the_latest_hundred_for_thirty_days() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    db.sql(
        "insert into bot_access_knocks (profile, principal, last_seen_ms, first_seen_ms)
         select 'personal', 'telegram:' || (1000 + n), bot_now_ms() - 1000 * (200 - n), 0
         from generate_series(1, 105) n",
    )
    .await;
    db.sql(
        "insert into bot_access_knocks (profile, principal, last_seen_ms, first_seen_ms)
         values ('personal', 'telegram:5', bot_now_ms() - 31::bigint * 24 * 3600 * 1000, 0)",
    )
    .await;
    let seen = db.store.recent_knocks(&profile()).await.unwrap();
    assert_eq!(seen.len(), 100);
    assert!(seen.iter().all(|k| k.principal != who("telegram:5")));
    db.store
        .record_knock(profile(), who("telegram:1"), None)
        .await
        .unwrap();
    let kept: i64 = db
        .scalar("select count(*) from bot_access_knocks where profile = 'personal'")
        .await;
    assert_eq!(kept, 100);
    let seen = db.store.recent_knocks(&profile()).await.unwrap();
    assert_eq!(seen[0].principal, who("telegram:1"));
    assert!(seen.iter().all(|k| k.principal != who("telegram:1001")));
}

/// Approval cards are worked out with `Rows::apply`, so it must write what the database writes.
#[tokio::test]
async fn the_database_applies_edits_the_way_rows_apply_does() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let edits = [
        (
            "telegram:2",
            set(Some("Two"), None, &[("browser", Level::Read)]),
        ),
        (
            "telegram:2",
            Edit::Set {
                person: None,
                levels: levels(&[("site", Level::Write)]),
            },
        ),
        ("telegram:9", set(None, Some(&["guest"]), &[])),
        ("telegram:2", Edit::Block { name: None }),
        ("telegram:2", set(None, None, &[("browser", Level::None)])),
        (
            "telegram:8",
            Edit::Block {
                name: Some("Eight".into()),
            },
        ),
        ("telegram:9", Edit::Remove),
        (
            "telegram:9",
            Edit::Set {
                person: None,
                levels: BTreeMap::new(),
            },
        ),
    ];
    let mut expected = Rows::default();
    for (at, (principal, edit)) in edits.into_iter().enumerate() {
        expected.apply(&who(principal), &edit);
        expected.version += 1;
        db.store
            .change_access(change(at as u64, principal, Action::Grant, edit))
            .await
            .unwrap();
        let stored = db.store.access_rows(&profile()).await.unwrap();
        assert_eq!(stored, expected, "after change {at}");
    }
}
