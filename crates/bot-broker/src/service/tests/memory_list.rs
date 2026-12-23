//! `memory.search` without a query lists what the requester may see, up to a cap, and says when there is more.

use super::*;
use bot_core::state::Visibility;
use serde_json::Value;

const SCOPES: [&str; 2] = ["run", "memory.search"];
const OWNER: &str = "local:owner";

fn world(notes: usize) -> World {
    let w = World::new();
    w.publish(
        base("r1")
            .role("owner", &SCOPES)
            .policy_scopes(&SCOPES)
            .build(),
    );
    w.ledger
        .add_run(run_context("personal", "r1", 1, OWNER, "main", &SCOPES));
    for n in 0..notes {
        w.memory.add(
            &format!("m{n:02}"),
            OWNER,
            Visibility::Private,
            &format!("note {n}"),
        );
    }
    w
}

fn search(w: &World, call: &str, args: &str) -> Value {
    serde_json::from_str(&done(w.call(call, "memory.search", args))).expect("a JSON result")
}

fn hits(result: &Value) -> usize {
    result["hits"].as_array().map_or(0, Vec::len)
}

#[test]
fn a_search_without_a_query_lists_up_to_fifty_and_flags_the_rest() {
    let w = world(55);
    for (call, args) in [("c1", "{}"), ("c2", r#"{"query":"  "}"#)] {
        let result = search(&w, call, args);
        assert_eq!(hits(&result), 50, "{args}");
        assert_eq!(result["more"], true, "{args}");
    }
    let few = search(&w, "c3", r#"{"limit":3}"#);
    assert_eq!((hits(&few), &few["more"]), (3, &Value::Bool(true)));

    let w = world(3);
    let all = search(&w, "c1", "{}");
    assert_eq!(hits(&all), 3);
    assert!(all.get("more").is_none(), "{all}");
}

#[test]
fn a_search_with_a_query_stays_within_its_own_cap() {
    let w = world(55);
    assert_eq!(hits(&search(&w, "c1", r#"{"query":"note"}"#)), 10);
    let wide = search(&w, "c2", r#"{"query":"note","limit":30}"#);
    assert_eq!(hits(&wide), 20);
    assert!(wide.get("more").is_none(), "{wide}");
}

#[test]
fn listed_notes_say_when_they_were_saved() {
    let w = world(1);
    // The double saves at the epoch and the clock stands in 1970: a date of this year.
    assert_eq!(search(&w, "c1", "{}")["hits"][0]["saved"], "01-01");
}
