//! Broker acceptance tests for `access.list`, `access.grant`, and `access.revoke`.
use super::*;
use bot_core::{
    access::{AccessBook, Book, Change, Edit, Knock, Level, Rows, overlay},
    builtin::{ACCESS_GRANT_TOOL, ACCESS_LIST_TOOL, ACCESS_REVOKE_TOOL},
    ledger::{ApprovalState, CallLedger},
    port::Reply,
    profile::ProfileCatalog,
    state::{ConversationKind, RunOrigin},
};
use std::{collections::BTreeMap, sync::Mutex};

const SCOPES: [&str; 6] = [
    "run",
    "browser.read",
    "browser.write",
    "access.list",
    "access.grant",
    "access.revoke",
];

fn who(id: &str) -> PrincipalId {
    PrincipalId(id.into())
}

fn access_snapshot(approve: &[&str]) -> Arc<Snapshot> {
    snapshot("personal", "r1")
        .role("owner", &SCOPES)
        .role("member", &["run", "browser.read"])
        .member("local:owner", &["owner"])
        .member("telegram:2", &["member"])
        .super_admin("local:owner")
        .policy_scopes(&SCOPES)
        .approve(approve)
        .feature("browser", "Browser", &["browser.read"], &["browser.write"])
        .tool("main", "browser.open", tool(Risk::Read, &["browser.read"]))
        .tool(
            "main",
            "browser.click",
            tool(Risk::Write, &["browser.write"]),
        )
        .tool(
            "main",
            "browser.clear",
            tool(Risk::Irreversible, &["browser.read"]),
        )
        .build()
}

#[derive(Default)]
struct Desk {
    declared: Mutex<Option<Arc<Snapshot>>>,
    rows: Mutex<Rows>,
    knocks: Mutex<Vec<Knock>>,
    writes: Mutex<Vec<Change>>,
}

impl Desk {
    fn knock(&self, id: &str, name: &str) {
        let mut knocks = self.knocks.lock().unwrap();
        knocks.retain(|k| k.principal != who(id));
        knocks.push(Knock {
            principal: who(id),
            name: Some(name.into()),
            last_seen_ms: 1,
            count: 1,
        });
    }

    fn set(&self, change: impl FnOnce(&mut Rows)) {
        let mut rows = self.rows.lock().unwrap();
        change(&mut rows);
        rows.version += 1;
    }

    fn writes(&self) -> Vec<Change> {
        self.writes.lock().unwrap().clone()
    }
}

impl AccessBook for Desk {
    fn read<'a>(&'a self, _: &'a ProfileId) -> Reply<'a, Book> {
        let book = Book {
            declared: self.declared.lock().unwrap().clone().expect("published"),
            rows: self.rows.lock().unwrap().clone(),
            knocks: self.knocks.lock().unwrap().clone(),
        };
        Box::pin(std::future::ready(Ok(book)))
    }

    fn write(&self, change: Change) -> Reply<'_, ()> {
        let mut rows = self.rows.lock().unwrap();
        if change.expected != rows.version {
            return Box::pin(std::future::ready(Err(Error::Conflict)));
        }
        rows.apply(&change.principal, &change.edit);
        rows.version += 1;
        self.writes.lock().unwrap().push(change);
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The catalog a host would serve: every snapshot with the desk's rows laid over it.
struct Overlaid {
    catalog: Arc<FakeCatalog>,
    desk: Arc<Desk>,
}

impl Overlaid {
    fn lay(&self, snapshot: Arc<Snapshot>) -> Arc<Snapshot> {
        overlay(&snapshot, &self.desk.rows.lock().unwrap()).map_or(snapshot, Arc::new)
    }
}

impl ProfileCatalog for Overlaid {
    fn active(&self) -> Arc<BTreeMap<ProfileId, Arc<Snapshot>>> {
        Arc::new(
            self.catalog
                .active()
                .iter()
                .map(|(id, s)| (id.clone(), self.lay(s.clone())))
                .collect(),
        )
    }

    fn lookup(&self, profile: &ProfileId, revision: &Revision) -> Option<Arc<Snapshot>> {
        self.catalog.lookup(profile, revision).map(|s| self.lay(s))
    }
}

struct Rig {
    w: World,
    desk: Arc<Desk>,
    broker: BrokerService,
}

fn run_of(
    run: &str,
    principal: &str,
    kind: ConversationKind,
    origin: RunOrigin,
    scopes: &[&str],
) -> RunContext {
    let mut ctx = run_context("personal", run, 1, principal, "main", scopes);
    ctx.conversation.kind = kind;
    ctx.origin = origin;
    ctx
}

impl Rig {
    fn new(approve: &[&str]) -> Self {
        let w = World::new();
        let snapshot = access_snapshot(approve);
        w.publish(snapshot.clone());
        let desk = Arc::new(Desk::default());
        *desk.declared.lock().unwrap() = Some(snapshot);
        let catalog = Arc::new(Overlaid {
            catalog: w.catalog.clone(),
            desk: desk.clone(),
        });
        let broker = BrokerService::new(
            Parts {
                catalog,
                memory: w.memory.clone(),
                ledger: w.ledger.clone(),
                effects: w.effects.clone(),
                audit: w.audit.clone(),
                runner: w.runner.clone(),
                sealer: Arc::new(FakeSealer),
                tracer: w.tracer.clone(),
                clock: w.clock.clone(),
                entropy: w.entropy.clone(),
            },
            Config::default(),
        )
        .with_access(desk.clone());
        w.ledger.add_run(run_of(
            "r-owner",
            "local:owner",
            ConversationKind::Cli,
            RunOrigin::Message,
            &SCOPES,
        ));
        Self { w, desk, broker }
    }

    fn call(&self, run: &str, call: &str, tool: &str, args: &str) -> Result<CallResult, Error> {
        self.w.call_on(&self.broker, run, 1, call, tool, args)
    }

    fn owner(&self, call: &str, tool: &str, args: &str) -> Result<CallResult, Error> {
        self.call("r-owner", call, tool, args)
    }

    fn decide(&self, nonce: &ApprovalId, actor: &str) -> Result<(), Error> {
        block_on(self.broker.decide(nonce.clone(), who(actor), true))
    }

    fn add_member_run(&self, run: &str, principal: &str) {
        self.w.ledger.add_run(run_of(
            run,
            principal,
            ConversationKind::Direct,
            RunOrigin::Message,
            &["run", "browser.read", "browser.write"],
        ));
    }

    fn verdicts(&self) -> Vec<(String, String)> {
        self.w.audit.verdicts()
    }

    fn audited(&self, action: &str, verdict: &str) -> bool {
        self.verdicts()
            .iter()
            .any(|(a, v)| a == action && v == verdict)
    }
}

const GRANT_NINE: &str = r#"{"person":"Nine","role":"member","features":{"browser":"write"}}"#;

#[test]
fn only_a_super_admin_can_use_the_access_tools() {
    let rig = Rig::new(&[]);
    rig.add_member_run("r-member", "telegram:2");
    let calls = [
        (ACCESS_LIST_TOOL, "{}"),
        (ACCESS_GRANT_TOOL, GRANT_NINE),
        (ACCESS_REVOKE_TOOL, r#"{"person":"telegram:2"}"#),
    ];
    for (at, (tool, args)) in calls.iter().enumerate() {
        let got = rig.call("r-member", &format!("c{at}"), tool, args);
        assert!(matches!(got, Err(Error::Denied)), "{tool}: {got:?}");
    }
    assert!(rig.desk.writes().is_empty());
    let denied = rig
        .verdicts()
        .iter()
        .filter(|(_, v)| v == "not_super_admin")
        .count();
    assert_eq!(denied, 3);
}

#[test]
fn schedules_wakes_and_api_runs_cannot_use_the_access_tools() {
    for (at, origin) in [
        RunOrigin::Schedule,
        RunOrigin::Wake,
        RunOrigin::Http,
        RunOrigin::Unknown,
    ]
    .into_iter()
    .enumerate()
    {
        let rig = Rig::new(&[]);
        let run = format!("r-{at}");
        rig.w.ledger.add_run(run_of(
            &run,
            "local:owner",
            ConversationKind::Scheduled,
            origin,
            &SCOPES,
        ));
        for (call, tool, args) in [
            ("c1", ACCESS_LIST_TOOL, "{}"),
            ("c2", ACCESS_GRANT_TOOL, GRANT_NINE),
            ("c3", ACCESS_REVOKE_TOOL, r#"{"person":"telegram:2"}"#),
        ] {
            let got = rig.call(&run, call, tool, args);
            assert!(
                matches!(got, Err(Error::Denied)),
                "{origin:?} {tool}: {got:?}"
            );
        }
        assert!(rig.audited("call.deny", "access_origin"), "{origin:?}");
        assert!(rig.desk.writes().is_empty());
    }
}

#[test]
fn the_list_names_people_only_in_a_dm_or_the_terminal() {
    let rig = Rig::new(&[]);
    rig.desk.knock("telegram:9", "Nine");
    rig.w.ledger.add_run(run_of(
        "r-channel",
        "local:owner",
        ConversationKind::Channel,
        RunOrigin::Message,
        &SCOPES,
    ));
    let refused = done(rig.call("r-channel", "c1", ACCESS_LIST_TOOL, "{}"));
    assert!(refused.contains(r#""code":"private_only""#), "{refused}");
    assert!(
        !refused.contains("Nine") && !refused.contains("telegram:"),
        "{refused}"
    );
    let listed = done(rig.owner("c1", ACCESS_LIST_TOOL, "{}"));
    for part in [
        r#""title":"Browser""#,
        r#""levels":["read","write"]"#,
        r#""person":"telegram:2""#,
        r#""person":"local:owner""#,
        r#""super_admin":true"#,
        r#""person":"telegram:9""#,
        r#""name":"Nine""#,
    ] {
        assert!(listed.contains(part), "{part} in {listed}");
    }
    assert!(rig.audited("access.inspect", "ok"));
}

#[test]
fn a_grant_waits_for_its_approval_and_then_does_what_the_card_showed() {
    let rig = Rig::new(&[]);
    rig.desk.knock("slack:home/U9ABCDE", "Nine");
    let nonce = awaiting(rig.owner("c1", ACCESS_GRANT_TOOL, GRANT_NINE));
    assert!(rig.desk.writes().is_empty());
    let stored = rig.w.ledger.stored_approval(&nonce);
    for part in [
        "Person",
        "slack:home/U9ABCDE",
        "Nine",
        "Browser",
        "none → write",
        "member",
        "adds a new person",
    ] {
        assert!(stored.card.0.contains(part), "{part} in {}", stored.card.0);
    }
    assert!(matches!(
        rig.decide(&nonce, "telegram:2"),
        Err(Error::Denied)
    ));
    rig.decide(&nonce, "local:owner").unwrap();
    let reply = done(rig.owner("c1", ACCESS_GRANT_TOOL, GRANT_NINE));
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    assert!(
        stored.card.0.contains("Role"),
        "the approver saw the base role"
    );
    assert!(
        !reply.contains("Role") && !reply.contains("member"),
        "{reply}"
    );
    assert_eq!(rig.w.ledger.approval_state(&nonce), ApprovalState::Consumed);
    let writes = rig.desk.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].principal, who("slack:home/U9ABCDE"));
    assert_eq!(writes[0].actor, "local:owner");
    assert_eq!(writes[0].expected, 0);
    assert!(rig.audited("access.apply", "ok"));
    // A replay answers from the ledger and writes nothing more.
    let again = done(rig.owner("c1", ACCESS_GRANT_TOOL, GRANT_NINE));
    assert_eq!(again, reply);
    assert_eq!(rig.desk.writes().len(), 1);
    // The new person can now use what was given.
    rig.add_member_run("r-new", "slack:home/U9ABCDE");
    done(rig.call("r-new", "c1", "browser.click", "{}"));
}

#[test]
fn a_change_worked_out_differently_after_the_card_is_asked_again() {
    let rig = Rig::new(&[]);
    rig.desk.knock("telegram:9", "Nine");
    let args = r#"{"person":"telegram:9","role":"member"}"#;
    let first = awaiting(rig.owner("c1", ACCESS_GRANT_TOOL, args));
    // The name on the card was theirs to choose; a new one makes the card untrue.
    rig.desk.knock("telegram:9", "Somebody else");
    assert!(matches!(
        rig.decide(&first, "local:owner"),
        Err(Error::Stale)
    ));
    assert_eq!(
        rig.w.ledger.approval_state(&first),
        ApprovalState::Superseded
    );
    let second = awaiting(rig.owner("c1", ACCESS_GRANT_TOOL, args));
    assert_ne!(first, second);
    rig.decide(&second, "local:owner").unwrap();
    // Changed again between the click and the run: nothing is written, and a new card is shown.
    rig.desk.set(|rows| {
        rows.levels
            .insert(who("telegram:9"), [("browser".into(), Level::Write)].into());
    });
    let third = awaiting(rig.owner("c1", ACCESS_GRANT_TOOL, args));
    assert_ne!(second, third);
    assert!(rig.desk.writes().is_empty());
}

#[test]
fn refusals_change_nothing_and_list_candidates_only_in_private() {
    let rig = Rig::new(&[]);
    rig.desk.knock("telegram:9", "Nine");
    rig.w.ledger.add_run(run_of(
        "r-channel",
        "local:owner",
        ConversationKind::Channel,
        RunOrigin::Message,
        &SCOPES,
    ));
    let unknown = r#"{"person":"Nobody"}"#;
    let private = done(rig.owner("c1", ACCESS_GRANT_TOOL, unknown));
    assert!(private.contains(r#""code":"person_unknown""#), "{private}");
    assert!(private.contains("telegram:9"), "{private}");
    let public = done(rig.call("r-channel", "c1", ACCESS_GRANT_TOOL, unknown));
    assert!(public.contains(r#""code":"person_unknown""#), "{public}");
    assert!(
        !public.contains("telegram:9") && !public.contains("candidates"),
        "{public}"
    );
    let own = done(rig.owner("c2", ACCESS_REVOKE_TOOL, r#"{"person":"local:owner"}"#));
    assert!(own.contains(r#""code":"super_admin""#), "{own}");
    let boss = done(rig.owner(
        "c3",
        ACCESS_GRANT_TOOL,
        r#"{"person":"telegram:9","role":"boss"}"#,
    ));
    assert!(boss.contains(r#""code":"role_unknown""#), "{boss}");
    assert!(rig.desk.writes().is_empty());
    assert!(rig.audited("access.reject", "person_unknown"));
}

#[test]
fn a_knock_name_that_could_mean_an_unnamed_member_asks_for_the_principal() {
    let rig = Rig::new(&[]);
    rig.desk.knock("telegram:9", "Nine");
    for (call, tool) in [("c1", ACCESS_GRANT_TOOL), ("c2", ACCESS_REVOKE_TOOL)] {
        let reply = done(rig.owner(call, tool, r#"{"person":"Nine"}"#));
        for part in [r#""code":"person_unverified""#, "telegram:9", "telegram:2"] {
            assert!(reply.contains(part), "{part} in {reply}");
        }
    }
    assert!(rig.desk.writes().is_empty());
    assert!(rig.audited("access.reject", "person_unverified"));
}

#[test]
fn a_revoke_applies_at_once_also_to_a_run_already_going() {
    let rig = Rig::new(&[]);
    rig.add_member_run("r-member", "telegram:2");
    done(rig.call("r-member", "c1", "browser.open", "{}"));
    let gone = done(rig.owner("c1", ACCESS_REVOKE_TOOL, r#"{"person":"telegram:2"}"#));
    assert!(gone.contains(r#""ok":true"#), "{gone}");
    assert!(rig.desk.writes()[0].edit == Edit::Block { name: None });
    assert!(matches!(
        rig.call("r-member", "c2", "browser.open", "{}"),
        Err(Error::Denied)
    ));
    // Even the finished call's receipt is not replayed to someone without access.
    assert!(matches!(
        rig.call("r-member", "c1", "browser.open", "{}"),
        Err(Error::Denied)
    ));
    assert!(rig.audited("call.deny", "member_unknown"));
}

#[test]
fn lowering_a_level_takes_the_scope_from_the_next_call() {
    let rig = Rig::new(&[]);
    rig.add_member_run("r-member", "telegram:2");
    done(rig.call("r-member", "c1", "browser.open", "{}"));
    let lower = r#"{"person":"telegram:2","features":{"browser":"none"}}"#;
    done(rig.owner("c1", ACCESS_REVOKE_TOOL, lower));
    assert!(matches!(
        rig.call("r-member", "c2", "browser.open", "{}"),
        Err(Error::Denied)
    ));
    assert!(rig.audited("call.deny", "scope_missing"));
    let raise = r#"{"person":"telegram:2","features":{"browser":"read"}}"#;
    let refused = done(rig.owner("c2", ACCESS_REVOKE_TOOL, raise));
    assert!(refused.contains(r#""code":"would_raise""#), "{refused}");
}

#[test]
fn a_revoked_requester_cannot_have_a_pending_approval_run() {
    let rig = Rig::new(&[]);
    rig.add_member_run("r-member", "telegram:2");
    let nonce = awaiting(rig.call("r-member", "c1", "browser.clear", "{}"));
    done(rig.owner("c1", ACCESS_REVOKE_TOOL, r#"{"person":"telegram:2"}"#));
    let got = rig.decide(&nonce, "telegram:2");
    assert!(matches!(got, Err(Error::Stale | Error::Denied)), "{got:?}");
    assert!(matches!(
        rig.call("r-member", "c1", "browser.clear", "{}"),
        Err(Error::Denied)
    ));
    assert!(rig.w.runner.jobs().is_empty(), "nothing ran");
}

#[test]
fn a_revoke_listed_for_approval_is_bound_to_its_card_too() {
    let rig = Rig::new(&[ACCESS_REVOKE_TOOL]);
    let args = r#"{"person":"telegram:2"}"#;
    let nonce = awaiting(rig.owner("c1", ACCESS_REVOKE_TOOL, args));
    assert!(rig.desk.writes().is_empty());
    assert!(
        rig.w
            .ledger
            .stored_approval(&nonce)
            .card
            .0
            .contains("blocks")
    );
    rig.decide(&nonce, "local:owner").unwrap();
    done(rig.owner("c1", ACCESS_REVOKE_TOOL, args));
    assert_eq!(rig.desk.writes().len(), 1);
}

#[test]
fn without_a_book_the_tools_are_unavailable() {
    let rig = Rig::new(&[]);
    let bare = rig.w.bare();
    // The world's plain catalog holds the same snapshot; only the book is missing.
    let got = rig
        .w
        .call_on(&bare, "r-owner", 1, "c1", ACCESS_LIST_TOOL, "{}");
    assert!(matches!(got, Err(Error::Unavailable)), "{got:?}");
}

#[test]
fn an_interrupted_change_waits_for_an_operator() {
    let rig = Rig::new(&[]);
    let args = r#"{"person":"telegram:2"}"#;
    let attempt = rig
        .w
        .tool_call("r-owner", 1, "c1", ACCESS_REVOKE_TOOL, args);
    let sealed = FakeSealer
        .seal(
            &bot_core::builtin::ACCESS_REVOKE.declaration(),
            &attempt.args,
        )
        .unwrap();
    block_on(rig.w.ledger.begin(
        attempt.attempt.clone(),
        CallId("c1".into()),
        ToolId(ACCESS_REVOKE_TOOL.into()),
        sealed.sha256,
    ))
    .unwrap();
    rig.w.ledger.force_started("r-owner", "c1", 0, "gone");
    let got = rig.owner("c1", ACCESS_REVOKE_TOOL, args);
    assert!(is_held(&got), "{got:?}");
    assert!(rig.desk.writes().is_empty());
}

#[test]
fn asking_for_what_someone_has_is_an_answer_not_a_failure() {
    let rig = Rig::new(&[]);
    let args = r#"{"person":"telegram:2","features":{"browser":"read"}}"#;
    let reply = done(rig.owner("c1", ACCESS_GRANT_TOOL, args));
    assert!(reply.contains(r#""unchanged":true"#), "{reply}");
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    assert!(rig.desk.writes().is_empty());
}

#[test]
fn a_refused_change_cannot_consume_an_approval_opened_for_another() {
    let rig = Rig::new(&[]);
    rig.desk.knock("slack:home/U9ABCDE", "Nine");
    let args = r#"{"person":"Nine","role":"member"}"#;
    let nonce = awaiting(rig.owner("c1", ACCESS_GRANT_TOOL, args));
    rig.decide(&nonce, "local:owner").unwrap();
    // The name now points at two people, so the approved call can no longer say who was meant.
    rig.desk.knock("slack:home/U8ABCDE", "Nine");
    let got = rig.owner("c1", ACCESS_GRANT_TOOL, args);
    assert!(matches!(got, Err(Error::Denied)), "{got:?}");
    assert!(rig.desk.writes().is_empty());
    assert!(rig.audited("call.deny", "access_changed"));
}

#[test]
fn a_long_list_shows_the_changed_people_and_counts_the_rest() {
    let rig = Rig::new(&[]);
    rig.desk.set(|rows| {
        for at in 0..150 {
            rows.people.insert(
                who(&format!("telegram:{}", 1000 + at)),
                bot_core::access::Person {
                    name: None,
                    roles: Some(["member".to_owned()].into()),
                },
            );
        }
    });
    let listed = done(rig.owner("c1", ACCESS_LIST_TOOL, "{}"));
    let body: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(body["people"].as_array().unwrap().len(), 100);
    assert_eq!(body["more_people"], 52, "150 added plus two profile people");
    assert!(
        body["people"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["from"] == "added")
    );
}
