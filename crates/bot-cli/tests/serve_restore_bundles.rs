//! Process-level tests for redeploy bundle storage and restoration: missing/corrupted bundles halt
//! activation with zero state mutation, `bot profile-bundle put` backfills validated `BOTPROFILE2`
//! bundles idempotently, and joining the active set backfills current bundles.
mod process_support;
mod restore_support;
use process_support::*;
use restore_support::*;
use std::path::PathBuf;

fn parked_with_a_pending_card() -> Option<(Cluster, PathBuf, PathBuf, String, String)> {
    let c = Cluster::new()?;
    let (v1, v2) = (
        c.profiles("v1", |_| {}),
        c.profiles("v2", instructions_changed),
    );
    let first = c.start(&v1, false, &["worker", "admin"]);
    let start = bot(
        &refs(&c.env(&v1)),
        &[
            "chat",
            "--no-wait",
            "--request-id",
            "parked-del",
            "Delete the walk event",
        ],
    );
    assert!(start.status.success(), "{}", text(&start));
    wait_card("approval card did not open", first.admin.as_ref().unwrap());
    let (r1, active) = (c.profile_revision(), c.schema.active());
    drop(first);
    Some((c, v1, v2, r1, active))
}

#[test]
fn a_missing_or_damaged_bundle_stops_the_start_and_changes_nothing_until_the_original_folder_fills_it()
 {
    let Some((c, v1, v2, r1, active)) = parked_with_a_pending_card() else {
        return;
    };
    let before = fingerprint(&c);
    assert!(before.contains("pending"), "{before}");
    c.q("truncate {s}.bot_profile_bundles");
    let env2 = c.env(&v2);
    let (code, out) = serve_that_must_stop(&refs(&env2), &["--role", "gateway", "--activate"])
        .expect("startup must fail when a pinned bundle is missing");
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains(&format!(
            "profile personal revision {r1}: stored bundle is missing"
        )),
        "{out}"
    );
    assert!(out.contains("bot profile-bundle put"), "{out}");
    assert_eq!(
        fingerprint(&c),
        before,
        "active set, attempts, runs, and pending cards must remain unchanged"
    );
    assert_eq!(c.schema.active(), active);
    // Simulate out-of-band corruption by bypassing the immutability check/trigger.
    for statement in [
        "alter table {s}.bot_profile_bundles drop constraint bot_profile_bundles_check".to_owned(),
        "alter table {s}.bot_profile_bundles disable trigger bot_profile_bundles_frozen".to_owned(),
        format!(
            "insert into {{s}}.bot_profile_bundles (profile, revision, bundle) values ('personal', '{r1}', convert_to('BOTPROFILE2 broken', 'UTF8'))"
        ),
    ] {
        let done = c.schema.exec(&statement);
        assert!(
            done.starts_with("ALTER TABLE") || done.starts_with("INSERT 0 1"),
            "{statement}: {done}"
        );
    }
    let (code, out) = serve_that_must_stop(&refs(&env2), &["--role", "gateway", "--activate"])
        .expect("startup must fail when a pinned bundle is corrupted");
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains(&format!(
            "profile personal revision {r1}: stored bundle is unreadable"
        )),
        "{out}"
    );
    assert_eq!(fingerprint(&c), before);
    // Bundles are immutable: `put` refuses to overwrite a conflicting row until removed.
    let folder = v1.join("personal");
    let args = ["profile-bundle", "put", folder.to_str().unwrap()];
    let blocked = bot(&refs(&env2), &args);
    assert!(!blocked.status.success(), "{}", text(&blocked));
    let blocked_msg = text(&blocked);
    let blocked_low = blocked_msg.to_ascii_lowercase();
    assert!(
        blocked_low.contains("different")
            || blocked_low.contains("already exists")
            || blocked_low.contains("corrupt")
            || blocked_low.contains("conflict"),
        "{blocked_msg}"
    );
    c.q(&format!(
        "delete from {{s}}.bot_profile_bundles where revision = '{r1}'"
    ));
    let filled = bot(&refs(&env2), &args);
    assert!(filled.status.success(), "{}", text(&filled));
    let filled_msg = text(&filled);
    assert!(
        filled_msg.contains("personal") && filled_msg.contains(&r1),
        "{filled_msg}"
    );
    assert_eq!(
        c.q(&format!(
            "select count(*) from {{s}}.bot_profile_bundles where revision = '{r1}'"
        )),
        "1"
    );
    let second = c.start(&v2, true, &["worker", "admin"]);
    assert_ne!(c.schema.active(), active, "new revision must be published");
    let admin = second.admin.as_ref().unwrap();
    let card = wait_card("pending card missing after redeploy", admin);
    let (status, body) = decide(admin, &card, true);
    assert_eq!(status, 200, "{body}");
    wait_until("approved call did not finish", || {
        c.q("select count(*) from {s}.bot_calls where tool = 'agenda.delete' and state = 'done'")
            == "1"
    });
    assert_eq!(
        c.q("select count(*) from {s}.bot_runs where state = 'dead'"),
        "0"
    );
}

#[test]
fn joining_the_same_set_fills_in_the_current_bundles_an_older_version_never_stored() {
    let Some(c) = Cluster::new() else {
        return;
    };
    let v1 = c.profiles("v1", |_| {});
    drop(c.start(&v1, false, &[]));
    wait_until("initial publish did not store current bundle", || {
        c.q("select count(*) from {s}.bot_profile_bundles") == "1"
    });
    c.q("truncate {s}.bot_profile_bundles");
    let active = c.schema.active();
    let _joined = c.start(&v1, false, &[]);
    assert_eq!(
        c.schema.active(),
        active,
        "joining the same set must not replace activation"
    );
    assert_eq!(
        c.q("select count(*) from {s}.bot_profile_bundles"),
        "1",
        "joining must backfill the current bundle"
    );
}

fn front_matter_profiles(c: &Cluster, tag: &str, changed: bool) -> PathBuf {
    c.profiles(tag, |personal| {
        if changed {
            instructions_changed(personal);
        }
        let folder = personal.join("skills/memo");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            "---\nname: memo\ndescription: HEADER_SENTINEL\n---\nVisible stable paragraph.\n",
        )
        .unwrap();
    })
}

#[test]
fn front_matter_bundle_backfills_idempotently_resumes_pending_card_and_refuses_invalid_dirs() {
    let Some(c) = Cluster::new() else {
        return;
    };
    let fm1 = front_matter_profiles(&c, "fm1", false);
    let fm2 = front_matter_profiles(&c, "fm2", true);
    let first = c.start(&fm1, false, &["worker", "admin"]);
    let start = bot(
        &refs(&c.env(&fm1)),
        &[
            "chat",
            "--no-wait",
            "--request-id",
            "parked-fm",
            "Delete the walk event",
        ],
    );
    assert!(start.status.success(), "{}", text(&start));
    wait_card("approval card did not open", first.admin.as_ref().unwrap());
    let (r1, active) = (c.profile_revision(), c.schema.active());
    drop(first);

    c.q("truncate {s}.bot_profile_bundles");
    let env2 = c.env(&fm2);
    let (code, out) = serve_that_must_stop(&refs(&env2), &["--role", "gateway", "--activate"])
        .expect("startup must fail when a pinned bundle is missing");
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains(&format!(
            "profile personal revision {r1}: stored bundle is missing"
        )),
        "{out}"
    );

    let fm1_dir = fm1.join("personal");
    let args = ["profile-bundle", "put", fm1_dir.to_str().unwrap()];
    for run in 0..2 {
        let filled = bot(&refs(&env2), &args);
        assert!(filled.status.success(), "run {run}: {}", text(&filled));
        let filled_msg = text(&filled);
        assert!(
            filled_msg.contains("personal") && filled_msg.contains(&r1),
            "run {run}: {filled_msg}"
        );
    }
    assert_eq!(
        c.q(&format!(
            "select count(*) from {{s}}.bot_profile_bundles where revision = '{r1}'"
        )),
        "1",
        "idempotent backfill must leave only one bundle row"
    );

    // Invalid profile directories (e.g. forbidden `allowed-tools`) are refused by `profile-bundle put`.
    let invalid = c.profiles("invalid_skill", |personal| {
        let folder = personal.join("skills/bad");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            "---\nallowed-tools: Bash\n---\nbody\n",
        )
        .unwrap();
    });
    let refused = bot(
        &refs(&env2),
        &[
            "profile-bundle",
            "put",
            invalid.join("personal").to_str().unwrap(),
        ],
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("skill-allowed-tools"),
        "{}",
        text(&refused)
    );

    let second = c.start(&fm2, true, &["worker", "admin"]);
    assert_ne!(c.schema.active(), active);
    let admin = second.admin.as_ref().unwrap();
    let card = wait_card("pending card missing after backfill", admin);
    let (status, body) = decide(admin, &card, true);
    assert_eq!(status, 200, "{body}");
    wait_until("approved call did not finish after backfill", || {
        c.q("select count(*) from {s}.bot_calls where tool = 'agenda.delete' and state = 'done'")
            == "1"
    });
    assert_eq!(
        c.q("select count(*) from {s}.bot_runs where state = 'dead'"),
        "0"
    );
}
