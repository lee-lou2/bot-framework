use super::super::{
    Book, Edit, Knock, Level, Rows,
    directory::people,
    plan::{Ask, Refusal, grant, revoke},
    tests::{levels, person, roles, world},
};
use crate::id::PrincipalId;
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

fn principals(refusal: &Refusal) -> Vec<&str> {
    let found = refusal.candidates().unwrap_or_default();
    found.iter().map(|c| c.principal.0.as_str()).collect()
}

#[test]
fn what_reads_like_an_id_is_never_looked_up_as_a_name() {
    let knocks = vec![
        knock("telegram:999", Some("123456789")),
        knock("slack:home/U999999", Some("U024ABCDE")),
        knock("telegram:998", Some("Telegram:42")),
        knock("telegram:997", Some("W12345")),
    ];
    let book = book(Rows::default(), knocks);
    for typed in [
        "123456789",
        "U024ABCDE",
        "@U024ABCDE",
        "Telegram:42",
        "W12345",
        "Kim: PM",
    ] {
        let ask = with(typed, Some("guest"), &[("browser", Level::Read)]);
        for refusal in [grant(&book, &ask), revoke(&book, &self::ask(typed))] {
            let refusal = refusal.unwrap_err();
            assert_eq!(refusal.code(), "person_unknown", "{typed}");
            assert!(principals(&refusal).contains(&"telegram:999"), "{typed}");
        }
    }
    // Short of an ID's shape it is still a name, and a principal is taken as given.
    let short = self::book(
        Rows::default(),
        vec![knock("slack:home/U999999", Some("WALLY"))],
    );
    let plan = grant(&short, &with("WALLY", Some("guest"), &[])).unwrap();
    assert_eq!(plan.principal, who("slack:home/U999999"));
    let plan = grant(&book, &with("telegram:123456789", Some("guest"), &[])).unwrap();
    assert_eq!(plan.principal, who("telegram:123456789"));
}

/// `slack:home/U111111` is in profile.yaml without a stored name; the stranger knocked as "Kim".
fn with_a_slack_member(rows: Rows, knocker: &str) -> Book {
    let mut declared = world();
    declared
        .members
        .insert(who("slack:home/U111111"), [String::from("member")].into());
    let mut book = book(rows, vec![knock(knocker, Some("Kim"))]);
    book.declared = Arc::new(declared);
    book
}

#[test]
fn a_knock_name_never_stands_in_for_a_member_nobody_has_named() {
    let book = with_a_slack_member(Rows::default(), "slack:home/U999999");
    let wanted = with("@Kim", Some("member"), &[("browser", Level::Write)]);
    let refusal = grant(&book, &wanted).unwrap_err();
    assert_eq!(refusal.code(), "person_unverified");
    // The stranger and the member of that surface; telegram members cannot be meant by a Slack mention.
    assert_eq!(
        principals(&refusal),
        ["slack:home/U999999", "slack:home/U111111"]
    );
    let refusal = revoke(&book, &with("@Kim", None, &[("browser", Level::None)])).unwrap_err();
    assert_eq!(refusal.code(), "person_unverified");
    assert_eq!(
        principals(&refusal),
        [
            "slack:home/U999999",
            "slack:home/U111111",
            "telegram:2",
            "telegram:3"
        ]
    );

    // Another surface: the grant goes through, and the card says the name is unverified.
    let elsewhere = with_a_slack_member(Rows::default(), "slack:other/U999999");
    let plan = grant(&elsewhere, &wanted).unwrap();
    assert_eq!(plan.principal, who("slack:other/U999999"));
    assert!(plan.card.contains_key("Name note"));

    // Once the member has a name on record, a stranger's "Kim" is the only Kim.
    let rows = Rows {
        people: [(who("slack:home/U111111"), person(Some("Lee"), None))].into(),
        ..Rows::default()
    };
    let named = with_a_slack_member(rows, "slack:home/U999999");
    let plan = grant(&named, &wanted).unwrap();
    assert_eq!(plan.principal, who("slack:home/U999999"));

    // The super admin alone being unnamed is the usual case and stops nothing.
    let mut declared = world();
    declared.members.retain(|p, _| p.0 == "telegram:1");
    let mut alone = self::book(Rows::default(), vec![knock("telegram:9", Some("Kim"))]);
    alone.declared = Arc::new(declared);
    let plan = grant(&alone, &with("Kim", Some("guest"), &[])).unwrap();
    assert_eq!(plan.principal, who("telegram:9"));
    assert_eq!(revoke(&alone, &ask("Kim")), Err(Refusal::NotAMember));
}

/// `world()` with names in profile.yaml: the owner is "Jake", telegram:2 "Kim", telegram:3 "Lee".
fn named(rows: Rows, knocks: Vec<Knock>) -> Book {
    let mut declared = world();
    declared.member_names = [
        ("telegram:1", "Jake"),
        ("telegram:2", "Kim"),
        ("telegram:3", "Lee"),
    ]
    .map(|(p, n)| (who(p), n.to_owned()))
    .into();
    let mut book = book(rows, knocks);
    book.declared = Arc::new(declared);
    book
}

#[test]
fn a_profile_name_finds_the_member_and_counts_as_a_namesake() {
    let book = named(Rows::default(), Vec::new());
    let plan = grant(&book, &with("kim", None, &[("browser", Level::Write)])).unwrap();
    assert_eq!(plan.principal, who("telegram:2"));
    assert_eq!(plan.card.get("Name").map(String::as_str), Some("Kim"));
    assert!(
        !plan.card.contains_key("Name note"),
        "the operator wrote it"
    );
    assert!(
        matches!(&plan.edit, Edit::Set { person: None, .. }),
        "no row, so no copy of the name"
    );
    let shared = named(Rows::default(), vec![knock("telegram:9", Some("Kim"))]);
    let refusal = grant(&shared, &ask("Kim")).unwrap_err();
    assert_eq!(refusal.code(), "person_ambiguous");
    assert_eq!(principals(&refusal), ["telegram:9", "telegram:2"]);
    // With everyone named, a stranger's own name is the only one of it.
    let other = named(Rows::default(), vec![knock("telegram:9", Some("Nine"))]);
    let plan = grant(&other, &with("Nine", Some("guest"), &[])).unwrap();
    assert_eq!(plan.principal, who("telegram:9"));
    assert_eq!(revoke(&other, &ask("Nine")), Err(Refusal::NotAMember));
}

#[test]
fn a_row_name_comes_before_the_profile_name() {
    let rows = Rows {
        people: [(who("telegram:2"), person(Some("Bo"), None))].into(),
        ..Rows::default()
    };
    let book = named(rows, Vec::new());
    let listed = people(&book);
    let names: Vec<_> = listed.iter().filter_map(|p| p.name.as_deref()).collect();
    assert_eq!(names, ["Jake", "Bo", "Lee"]);
    assert!(matches!(
        grant(&book, &ask("Kim")),
        Err(Refusal::UnknownPerson(_))
    ));
    let plan = grant(&book, &with("Bo", None, &[("browser", Level::Write)])).unwrap();
    assert_eq!(plan.principal, who("telegram:2"));
}

#[test]
fn a_change_never_copies_the_profile_name_into_the_row() {
    let book = named(Rows::default(), Vec::new());
    let same = Ask {
        name: Some("Kim".into()),
        ..ask("telegram:2")
    };
    assert_eq!(grant(&book, &same), Err(Refusal::Unchanged));
    let plan = grant(&book, &with("Kim", Some("guest"), &[])).unwrap();
    assert_eq!(
        plan.edit,
        Edit::Set {
            person: Some(person(None, roles(&["guest"]))),
            levels: Default::default(),
        }
    );
    let renamed = Ask {
        name: Some("Kimmy".into()),
        ..ask("telegram:2")
    };
    let plan = grant(&book, &renamed).unwrap();
    assert_eq!(
        plan.card.get("Change").map(String::as_str),
        Some("names them")
    );
}

#[test]
fn a_super_admins_name_is_taken_too() {
    let alone = named(Rows::default(), Vec::new());
    assert_eq!(grant(&alone, &ask("Jake")), Err(Refusal::SuperAdmin));
    let copied = named(Rows::default(), vec![knock("telegram:9", Some("jake"))]);
    let refusal = grant(&copied, &ask("Jake")).unwrap_err();
    assert_eq!(refusal.code(), "person_ambiguous");
    assert_eq!(principals(&refusal), ["telegram:9"]);
}
