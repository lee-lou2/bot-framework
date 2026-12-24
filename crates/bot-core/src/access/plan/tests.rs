use super::*;
use crate::access::{
    Knock, Rows,
    tests::{levels, person, roles, world},
};
use std::sync::Arc;

fn who(id: &str) -> PrincipalId {
    PrincipalId(id.to_owned())
}

fn knock(id: &str, name: Option<&str>) -> Knock {
    Knock {
        principal: who(id),
        name: name.map(str::to_owned),
        last_seen_ms: 1,
        count: 1,
    }
}

fn book(rows: Rows, knocks: Vec<Knock>) -> Book {
    Book {
        declared: Arc::new(world()),
        rows,
        knocks,
    }
}

fn empty() -> Book {
    book(Rows::default(), Vec::new())
}

fn ask(person: &str) -> Ask {
    Ask {
        person: person.to_owned(),
        ..Ask::default()
    }
}

fn with(person: &str, role: Option<&str>, features: &[(&str, Level)]) -> Ask {
    Ask {
        role: role.map(str::to_owned),
        features: levels(features),
        ..ask(person)
    }
}

/// What `plan.card` stands for plans the same change again.
fn round_trips(book: &Book, granting: bool, plan: &Plan) {
    let ask = Ask::from_card(&book.declared, &plan.card).expect("a card reads back");
    let again = if granting {
        grant(book, &ask)
    } else {
        revoke(book, &ask)
    };
    assert_eq!(again.as_ref(), Ok(plan), "{ask:?}");
}

fn card(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn a_new_person_needs_a_role_when_more_than_one_can_be_given() {
    let wanted = vec!["guest".to_owned(), "member".to_owned()];
    assert_eq!(
        grant(&empty(), &ask("telegram:9")),
        Err(Refusal::RoleNeeded(wanted))
    );
    let mut declared = world();
    declared.roles.remove("member");
    let mut only = empty();
    only.declared = Arc::new(declared);
    let plan = grant(&only, &ask("telegram:9")).unwrap();
    assert_eq!(plan.card.get("Role").map(String::as_str), Some("guest"));
}

#[test]
fn granting_a_new_person_shows_who_and_every_new_level() {
    let plan = grant(
        &empty(),
        &with(
            "telegram:9",
            Some("guest"),
            &[("browser", Level::Write), ("site", Level::Read)],
        ),
    )
    .unwrap();
    assert_eq!(
        plan.card,
        card(&[
            ("Person", "telegram:9"),
            ("Change", "adds a new person"),
            ("Role", "guest"),
            ("Access: Browser", "none → write"),
            ("Access: Website", "none → read"),
        ])
    );
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: Some(person(None, roles(&["guest"]))),
            levels: levels(&[("browser", Level::Write), ("site", Level::Read)]),
        }
    );
    round_trips(&empty(), true, &plan);
}

#[test]
fn a_name_from_a_knock_points_at_the_person_and_says_it_is_unverified() {
    // No member without a name shares the knocker's surface.
    let knocker = "slack:home/U9ABCDE";
    let book = book(Rows::default(), vec![knock(knocker, Some("Nine"))]);
    for said in ["Nine", "@nine", " NINE "] {
        let plan = grant(&book, &with(said, Some("guest"), &[])).unwrap();
        assert_eq!(plan.principal, who(knocker), "{said}");
        assert_eq!(plan.name.as_deref(), Some("Nine"));
        assert_eq!(
            plan.card.get("Name note").map(String::as_str),
            Some("chosen by them, not verified")
        );
        round_trips(&book, true, &plan);
    }
}

#[test]
fn a_shared_or_unknown_name_changes_nothing_and_lists_candidates() {
    let shared = book(
        Rows {
            people: [(who("telegram:8"), person(Some("Sam"), roles(&["guest"])))].into(),
            ..Rows::default()
        },
        vec![knock("telegram:9", Some("sam"))],
    );
    let Err(Refusal::Ambiguous(found)) = grant(&shared, &ask("Sam")) else {
        panic!("two people are called Sam");
    };
    let principals: BTreeSet<&str> = found.iter().map(|c| c.principal.0.as_str()).collect();
    assert_eq!(principals, BTreeSet::from(["telegram:8", "telegram:9"]));
    let Err(Refusal::UnknownPerson(found)) = grant(&shared, &ask("Nobody")) else {
        panic!("no one is called Nobody");
    };
    assert_eq!(
        found.first().map(|c| c.principal.clone()),
        Some(who("telegram:9"))
    );
    assert!(
        found.iter().all(|c| c.principal != who("telegram:1")),
        "a super admin is not offered"
    );
}

#[test]
fn super_admins_service_principals_and_nonsense_are_refused() {
    let book = empty();
    for (said, refusal) in [
        ("telegram:1", Refusal::SuperAdmin),
        ("service:cron", Refusal::NotAPerson),
        ("http:api/robot", Refusal::NotAPerson),
    ] {
        let ask = with(said, Some("guest"), &[("browser", Level::Read)]);
        assert_eq!(grant(&book, &ask), Err(refusal.clone()), "grant {said}");
        assert_eq!(
            revoke(&book, &self::ask(said)),
            Err(refusal),
            "revoke {said}"
        );
    }
}

#[test]
fn unknown_features_levels_and_roles_are_named() {
    let book = empty();
    let known = vec!["browser", "chat", "notes", "site"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        grant(&book, &with("telegram:2", None, &[("mail", Level::Read)])),
        Err(Refusal::UnknownFeature(known))
    );
    assert_eq!(
        grant(&book, &with("telegram:2", None, &[("chat", Level::Read)])),
        Err(Refusal::UnavailableLevel("Chat".into()))
    );
    assert_eq!(
        grant(&book, &with("telegram:2", None, &[("notes", Level::Write)])),
        Err(Refusal::UnavailableLevel("Notes".into()))
    );
    assert_eq!(
        grant(
            &book,
            &with("telegram:2", None, &[("browser", Level::None)])
        ),
        Err(Refusal::UnavailableLevel("Browser".into())),
        "access.grant never takes access away with none"
    );
    let roles = vec!["guest", "member", "owner"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        grant(&book, &with("telegram:2", Some("boss"), &[])),
        Err(Refusal::UnknownRole(roles))
    );
    let mut plain = world();
    plain.features.clear();
    let mut off = empty();
    off.declared = Arc::new(plain);
    assert_eq!(grant(&off, &ask("telegram:2")), Err(Refusal::Disabled));
}

#[test]
fn asking_for_what_someone_already_has_is_not_a_change() {
    let book = empty();
    let ask = with(
        "telegram:2",
        None,
        &[("browser", Level::Read), ("chat", Level::Write)],
    );
    assert_eq!(grant(&book, &ask), Err(Refusal::Unchanged));
    let higher = with("telegram:2", None, &[("browser", Level::Write)]);
    let plan = grant(&book, &higher).unwrap();
    assert_eq!(
        plan.card,
        card(&[
            ("Person", "telegram:2"),
            ("Access: Browser", "read → write"),
        ])
    );
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: None,
            levels: levels(&[("browser", Level::Write)]),
        }
    );
    round_trips(&book, true, &plan);
}

#[test]
fn a_role_change_is_shown_and_keeps_the_levels_asked_for() {
    let book = empty();
    let plan = grant(
        &book,
        &with("telegram:2", Some("owner"), &[("browser", Level::Write)]),
    )
    .unwrap();
    assert_eq!(
        plan.card.get("Change").map(String::as_str),
        Some("role: member → owner")
    );
    let Edit::Set {
        person: Some(row),
        levels,
    } = &plan.edit
    else {
        panic!("{:?}", plan.edit);
    };
    assert_eq!(row.roles, roles(&["owner"]));
    assert_eq!(levels.get("browser"), Some(&Level::Write));
    round_trips(&book, true, &plan);
}

#[test]
fn granting_a_blocked_profile_person_restores_their_profile_roles() {
    let rows = Rows {
        people: [(who("telegram:2"), person(None, roles(&[])))].into(),
        ..Rows::default()
    };
    let book = book(rows, Vec::new());
    let plan = grant(&book, &ask("telegram:2")).unwrap();
    assert_eq!(
        plan.card.get("Change").map(String::as_str),
        Some("unblocks")
    );
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: Some(person(None, None)),
            levels: BTreeMap::new(),
        }
    );
    round_trips(&book, true, &plan);
}

#[test]
fn revoking_only_lowers() {
    let book = empty();
    let plan = revoke(
        &book,
        &with("telegram:2", None, &[("browser", Level::None)]),
    )
    .unwrap();
    assert_eq!(
        plan.card,
        card(&[("Person", "telegram:2"), ("Access: Browser", "read → none")])
    );
    round_trips(&book, false, &plan);
    assert_eq!(
        revoke(
            &book,
            &with("telegram:3", None, &[("browser", Level::Read)])
        ),
        Err(Refusal::Raises(vec!["Browser".into()]))
    );
    assert_eq!(
        revoke(&book, &with("telegram:2", None, &[("site", Level::Read)])),
        Err(Refusal::Raises(vec!["Website".into()]))
    );
    assert_eq!(
        revoke(&book, &with("telegram:2", None, &[("chat", Level::Read)])),
        Err(Refusal::UnavailableLevel("Chat".into()))
    );
}

#[test]
fn a_revoke_is_pinned_even_when_the_role_does_not_give_the_feature() {
    let book = empty();
    let plan = revoke(
        &book,
        &with("telegram:3", None, &[("browser", Level::None)]),
    )
    .unwrap();
    let Edit::Set { levels, .. } = &plan.edit else {
        panic!();
    };
    assert_eq!(levels.get("browser"), Some(&Level::None));
    let pinned = Rows {
        levels: [(who("telegram:3"), levels.clone())].into(),
        ..Rows::default()
    };
    assert_eq!(
        revoke(
            &self::book(pinned, Vec::new()),
            &with("telegram:3", None, &[("browser", Level::None)])
        ),
        Err(Refusal::Unchanged)
    );
}

#[test]
fn without_features_an_added_person_is_removed_and_a_profile_person_blocked() {
    let rows = Rows {
        people: [(who("telegram:9"), person(Some("Nine"), roles(&["guest"])))].into(),
        ..Rows::default()
    };
    let added = book(rows, Vec::new());
    // A row name came from chat and telegram has profile members, so a revoke wants the principal.
    let refused = revoke(&added, &ask("nine")).unwrap_err();
    assert_eq!(refused.code(), "person_unverified");
    let plan = revoke(&added, &ask("telegram:9")).unwrap();
    assert_eq!(plan.edit, Edit::Remove);
    assert_eq!(plan.card.get("Change").map(String::as_str), Some("removes"));
    round_trips(&added, false, &plan);

    let listed = empty();
    let plan = revoke(&listed, &ask("telegram:2")).unwrap();
    assert_eq!(plan.edit, Edit::Block { name: None });
    assert_eq!(plan.card.get("Change").map(String::as_str), Some("blocks"));
    round_trips(&listed, false, &plan);

    let blocked = book(
        Rows {
            people: [(who("telegram:2"), person(None, roles(&[])))].into(),
            ..Rows::default()
        },
        Vec::new(),
    );
    assert_eq!(
        revoke(&blocked, &ask("telegram:2")),
        Err(Refusal::Unchanged)
    );
    assert_eq!(
        revoke(&empty(), &ask("telegram:42")),
        Err(Refusal::NotAMember)
    );
    // Where no profile member shares the surface, a knocker is simply not a member.
    let other = book(
        Rows::default(),
        vec![knock("slack:home/U9ABCDE", Some("Nine"))],
    );
    assert_eq!(revoke(&other, &ask("Nine")), Err(Refusal::NotAMember));
}

#[test]
fn a_demotion_says_which_levels_it_leaves_in_place() {
    let rows = Rows {
        version: 1,
        people: [(who("telegram:9"), person(Some("Lee"), roles(&["member"])))].into(),
        levels: [(
            who("telegram:9"),
            levels(&[("browser", Level::Write), ("notes", Level::None)]),
        )]
        .into(),
    };
    let book = book(rows, Vec::new());
    let plan = grant(&book, &with("telegram:9", Some("guest"), &[])).unwrap();
    assert_eq!(
        plan.card,
        card(&[
            ("Person", "telegram:9"),
            ("Name", "Lee"),
            ("Change", "role: member → guest"),
            ("Role", "guest"),
            ("Also: Chat", "write → none"),
            ("Kept: Browser", "write"),
        ])
    );
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: Some(person(Some("Lee"), roles(&["guest"]))),
            levels: BTreeMap::new(),
        }
    );
    round_trips(&book, true, &plan);
    // A level the new role gives anyway is nothing to point out, and neither is one set by this change.
    let plan = grant(
        &book,
        &with("telegram:9", Some("guest"), &[("browser", Level::Read)]),
    )
    .unwrap();
    assert!(
        plan.card.keys().all(|k| !k.starts_with("Kept: ")),
        "{:?}",
        plan.card
    );
}

#[test]
fn a_card_from_another_tool_is_not_read_as_access() {
    let declared = world();
    assert!(Ask::from_card(&declared, &BTreeMap::new()).is_none());
    let bad = card(&[
        ("Person", "telegram:2"),
        ("Access: Vanished", "none → read"),
    ]);
    assert!(Ask::from_card(&declared, &bad).is_none());
    let bad = card(&[
        ("Person", "telegram:2"),
        ("Access: Browser", "none → admin"),
    ]);
    assert!(Ask::from_card(&declared, &bad).is_none());
}

#[test]
fn a_card_also_lists_what_changes_without_being_asked_for() {
    // A level left over from before would reach the new person, so the card must say so.
    let leftover = Rows {
        levels: [(who("telegram:9"), levels(&[("site", Level::Write)]))].into(),
        ..Rows::default()
    };
    let book = book(leftover, Vec::new());
    let plan = grant(&book, &with("telegram:9", Some("member"), &[])).unwrap();
    assert_eq!(
        plan.card,
        card(&[
            ("Person", "telegram:9"),
            ("Change", "adds a new person"),
            ("Role", "member"),
            ("Also: Browser", "none → read"),
            ("Also: Chat", "none → write"),
            ("Also: Website", "none → write"),
        ])
    );
    round_trips(&book, true, &plan);

    // A role change that drops a feature shows that too.
    let plan = grant(&empty(), &with("telegram:2", Some("guest"), &[])).unwrap();
    assert_eq!(
        plan.card.get("Also: Browser").map(String::as_str),
        Some("read → none")
    );
    assert_eq!(
        plan.card.get("Also: Chat").map(String::as_str),
        Some("write → none")
    );
    assert_eq!(plan.card.get("Also: Website"), None);
    let plan = revoke(&empty(), &ask("telegram:2")).unwrap();
    assert_eq!(
        plan.card.get("Also: Browser").map(String::as_str),
        Some("read → none")
    );
}

#[test]
fn a_profile_member_can_be_named_and_an_old_knock_adds_no_name() {
    let book = empty();
    let named = Ask {
        name: Some("Alex".into()),
        ..ask("telegram:2")
    };
    let plan = grant(&book, &named).unwrap();
    assert_eq!(
        plan.card,
        card(&[
            ("Person", "telegram:2"),
            ("Name", "Alex"),
            ("Change", "names them"),
        ])
    );
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: Some(person(Some("Alex"), None)),
            levels: BTreeMap::new(),
        }
    );
    round_trips(&book, true, &plan);

    // telegram:2 once knocked, before profile.yaml listed them: the card must not pick that name up.
    let knocked = self::book(Rows::default(), vec![knock("telegram:2", Some("Old"))]);
    let plan = grant(
        &knocked,
        &with("telegram:2", None, &[("browser", Level::Write)]),
    )
    .unwrap();
    assert_eq!(plan.name, None);
    assert_eq!(plan.card.get("Name"), None);
    round_trips(&knocked, true, &plan);
}

#[test]
fn the_model_is_not_told_the_base_role() {
    let added = grant(&empty(), &with("telegram:9", Some("guest"), &[])).unwrap();
    assert_eq!(added.card.get("Role").map(String::as_str), Some("guest"));
    assert_eq!(
        added.without_roles(),
        card(&[("Person", "telegram:9"), ("Change", "adds a new person")])
    );
    let moved = grant(&empty(), &with("telegram:2", Some("guest"), &[])).unwrap();
    assert!(moved.card["Change"].starts_with("role: "));
    assert!(moved.without_roles().iter().all(|(label, value)| {
        !["Role", "Change"].contains(&label.as_str())
            && !value.contains("guest")
            && !value.contains("member")
    }));
}
