use super::*;
use crate::{
    id::{AgentId, ProfileId, Revision},
    profile::{Agent, Policy},
    scope::effective,
};

fn set(items: &[&str]) -> Scopes {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn who(id: &str) -> PrincipalId {
    PrincipalId(id.to_owned())
}

pub(super) fn feature(title: &str, read: &[&str], write: &[&str]) -> Feature {
    Feature {
        title: title.to_owned(),
        read: set(read),
        write: set(write),
    }
}

/// telegram:1 is the super admin (owner), telegram:2 a member, telegram:3 a guest, plus a service principal.
pub(super) fn world() -> Snapshot {
    let all = [
        "run",
        "browser.read",
        "browser.write",
        "site.read",
        "site.write",
        "chat.post",
        "notes.read",
    ];
    let agent = Agent {
        dir: "agents/main".to_owned(),
        description: String::new(),
        builtin: BTreeSet::new(),
        parent: None,
        model: "m".to_owned(),
        instructions: String::new(),
        env: BTreeMap::new(),
        scopes: set(&all),
        skills: BTreeMap::new(),
        knowledge: Vec::new(),
        memory_seeds: Vec::new(),
        triggers: Vec::new(),
        tool_exposure: Default::default(),
        context: Default::default(),
        reply_split: false,
        parallel_reads: false,
        guard_yaml: None,
    };
    let roles = [
        ("owner", set(&all)),
        ("member", set(&["run", "browser.read", "chat.post"])),
        ("guest", set(&["run"])),
    ];
    Snapshot {
        id: ProfileId("personal".into()),
        revision: Revision("r1".into()),
        policy_revision: Revision("p1".into()),
        timezone: "UTC".into(),
        model: "m".into(),
        agents: [(AgentId("main".into()), agent)].into(),
        bindings: BTreeMap::new(),
        roles: roles.map(|(n, s)| (n.to_owned(), s)).into(),
        members: [
            ("telegram:1", "owner"),
            ("telegram:2", "member"),
            ("telegram:3", "guest"),
            ("service:cron", "member"),
        ]
        .map(|(p, r)| (who(p), BTreeSet::from([r.to_owned()])))
        .into(),
        features: [
            (
                "browser".to_owned(),
                feature("Browser", &["browser.read"], &["browser.write"]),
            ),
            ("chat".to_owned(), feature("Chat", &[], &["chat.post"])),
            ("notes".to_owned(), feature("Notes", &["notes.read"], &[])),
            (
                "site".to_owned(),
                feature("Website", &["site.read"], &["site.write"]),
            ),
        ]
        .into(),
        levels: BTreeMap::new(),
        member_names: Default::default(),
        super_admins: [who("telegram:1")].into(),
        policy: Policy {
            scopes: set(&all),
            agents: BTreeMap::new(),
            approve: BTreeSet::new(),
        },
        secrets: Vec::new(),
        guard_yaml: None,
    }
}

pub(super) fn roles(names: &[&str]) -> Option<BTreeSet<String>> {
    Some(names.iter().map(|r| (*r).to_owned()).collect())
}

pub(super) fn person(name: Option<&str>, role_names: Option<BTreeSet<String>>) -> Person {
    Person {
        name: name.map(str::to_owned),
        roles: role_names,
    }
}

pub(super) fn levels(pairs: &[(&str, Level)]) -> BTreeMap<String, Level> {
    pairs.iter().map(|(f, l)| ((*f).to_owned(), *l)).collect()
}

fn rows(people: &[(&str, Person)], chosen: &[(&str, &[(&str, Level)])]) -> Rows {
    Rows {
        version: 1,
        people: people.iter().map(|(p, v)| (who(p), v.clone())).collect(),
        levels: chosen.iter().map(|(p, l)| (who(p), levels(l))).collect(),
    }
}

fn scopes_of(snapshot: &Snapshot, id: &str) -> Scopes {
    scope::role_scopes(snapshot, &who(id)).unwrap_or_default()
}

fn applied(rows: &Rows) -> Snapshot {
    overlay(&world(), rows).unwrap_or_else(world)
}

#[test]
fn rows_that_change_nothing_leave_the_snapshot_alone() {
    assert!(overlay(&world(), &Rows::default()).is_none());
    let mut plain = world();
    plain.features.clear();
    let rows = rows(&[("telegram:9", person(None, roles(&["owner"])))], &[]);
    assert!(overlay(&plain, &rows).is_none(), "no features, no overlay");
    assert!(overlay(&world(), &rows).is_some());
}

#[test]
fn a_row_adds_a_person_and_replaces_the_roles_of_another() {
    let rows = rows(
        &[
            ("telegram:9", person(Some("Nine"), roles(&["guest"]))),
            ("telegram:3", person(None, roles(&["member"]))),
        ],
        &[],
    );
    let snap = applied(&rows);
    assert_eq!(scopes_of(&snap, "telegram:9"), set(&["run"]));
    assert_eq!(
        scopes_of(&snap, "telegram:3"),
        set(&["run", "browser.read", "chat.post"])
    );
    // Profile people without rows keep their roles.
    assert_eq!(
        scopes_of(&snap, "telegram:2"),
        scopes_of(&world(), "telegram:2")
    );
}

#[test]
fn a_level_drops_every_scope_of_its_feature_and_adds_that_level() {
    let case = |level| {
        let snap = applied(&rows(&[], &[("telegram:2", &[("browser", level)])]));
        scopes_of(&snap, "telegram:2")
    };
    assert_eq!(case(Level::None), set(&["run", "chat.post"]));
    assert_eq!(
        case(Level::Read),
        set(&["run", "chat.post", "browser.read"])
    );
    assert_eq!(
        case(Level::Write),
        set(&["run", "chat.post", "browser.read", "browser.write"]),
        "write includes read"
    );
}

#[test]
fn an_empty_role_list_blocks_a_person() {
    let snap = applied(&rows(&[("telegram:2", person(None, roles(&[])))], &[]));
    assert!(scope::role_scopes(&snap, &who("telegram:2")).is_none());
    assert!(effective(&snap, &who("telegram:2"), &AgentId("main".into())).is_none());
    // A level on a blocked person has nothing to work on.
    let snap = applied(&rows(
        &[("telegram:2", person(None, roles(&[])))],
        &[("telegram:2", &[("browser", Level::Write)])],
    ));
    assert!(snap.levels.is_empty());
}

#[test]
fn super_admins_and_non_people_are_left_to_the_profile() {
    let rows = rows(
        &[
            ("telegram:1", person(None, roles(&[]))),
            ("service:cron", person(None, roles(&["owner"]))),
            ("http:api/robot", person(None, roles(&["owner"]))),
        ],
        &[
            ("telegram:1", &[("browser", Level::None)]),
            ("service:cron", &[("browser", Level::Write)]),
        ],
    );
    assert!(overlay(&world(), &rows).is_none());
}

#[test]
fn unknown_roles_and_features_are_ignored() {
    let rows = rows(
        &[
            ("telegram:2", person(None, roles(&["gone"]))),
            ("telegram:3", person(None, roles(&["gone", "member"]))),
        ],
        &[("telegram:3", &[("vanished", Level::Write)])],
    );
    let snap = applied(&rows);
    assert!(
        !snap.members.contains_key(&who("telegram:2")),
        "a row with no declared role left blocks rather than falling back"
    );
    assert_eq!(
        snap.members.get(&who("telegram:3")),
        roles(&["member"]).as_ref()
    );
    assert!(snap.levels.is_empty());
}

#[test]
fn rows_for_a_feature_removed_from_the_profile_no_longer_count() {
    let rows = rows(&[], &[("telegram:2", &[("browser", Level::None)])]);
    let mut without = world();
    without.features.remove("browser");
    assert!(overlay(&without, &rows).is_none());
    assert!(scopes_of(&without, "telegram:2").contains("browser.read"));
    assert!(!scopes_of(&applied(&rows), "telegram:2").contains("browser.read"));
}

#[test]
fn the_profile_ceiling_still_applies_to_what_a_level_gives() {
    let mut narrow = world();
    narrow.policy.scopes.remove("browser.write");
    let rows = rows(&[], &[("telegram:2", &[("browser", Level::Write)])]);
    let snap = overlay(&narrow, &rows).unwrap();
    assert!(!held_scopes(&snap, &who("telegram:2")).contains("browser.write"));
    assert!(held_scopes(&snap, &who("telegram:2")).contains("browser.read"));
}

#[test]
fn standing_names_what_a_person_holds() {
    let both = feature("B", &["r"], &["w"]);
    assert_eq!(both.standing(&set(&[])), "none");
    assert_eq!(both.standing(&set(&["r"])), "read");
    assert_eq!(both.standing(&set(&["r", "w"])), "write");
    assert_eq!(both.standing(&set(&["w"])), "partial");
    assert_eq!(feature("R", &["r"], &[]).standing(&set(&["r"])), "read");
    assert_eq!(feature("W", &[], &["w"]).standing(&set(&["w"])), "write");
    assert_eq!(feature("W", &[], &["w"]).standing(&set(&[])), "none");
}

#[test]
fn the_summary_lists_every_feature_with_the_requesters_level() {
    let snap = applied(&rows(&[], &[("telegram:2", &[("site", Level::Write)])]));
    assert_eq!(
        summary(&snap, &who("telegram:2")).as_deref(),
        Some("Browser=read, Chat=write, Notes=none, Website=write")
    );
    assert_eq!(
        summary(&snap, &who("telegram:99")).as_deref(),
        Some("Browser=none, Chat=none, Notes=none, Website=none")
    );
    let mut plain = world();
    plain.features.clear();
    assert!(summary(&plain, &who("telegram:2")).is_none());
}
