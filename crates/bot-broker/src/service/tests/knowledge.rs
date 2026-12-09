//! Built-in `knowledge.search` and `knowledge.read` host-scope binding, timezone date, preflight, and replay tests.

use super::*;
use crate::service::preflight::Preflight;
use bot_core::{
    cli::CliRefusal,
    knowledge::{KnowledgeContext, KnowledgePort, KnowledgeReadReq, KnowledgeSearchReq},
};
use serde_json::{Value, json};
use std::sync::Mutex;

#[derive(Default)]
struct RecordingKnowledge {
    searches: Mutex<Vec<KnowledgeSearchReq>>,
    reads: Mutex<Vec<KnowledgeReadReq>>,
}

impl KnowledgePort for RecordingKnowledge {
    fn context_for(
        &self,
        _: &ProfileId,
        _: &AgentId,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<KnowledgeContext>, Error> {
        Ok(None)
    }

    fn search(&self, _: &ProfileId, _: &AgentId, req: KnowledgeSearchReq) -> Result<String, Error> {
        let seen_scope = req.scope.clone();
        let seen_date = req.as_of_date.clone();
        let seen_query = req.query.clone();
        self.searches.lock().unwrap().push(req);
        Ok(json!({
            "hits": [{"doc_id": "policy/shipping", "scope": seen_scope, "as_of": seen_date, "query": seen_query}],
            "abstained": false
        })
        .to_string())
    }

    fn read_doc(
        &self,
        _: &ProfileId,
        _: &AgentId,
        req: KnowledgeReadReq,
    ) -> Result<Option<String>, Error> {
        let seen_scope = req.scope.clone();
        let seen_date = req.as_of_date.clone();
        let doc_id = req.doc_id.clone();
        self.reads.lock().unwrap().push(req);
        if doc_id == "missing" {
            return Ok(None);
        }
        Ok(Some(
            json!({"doc_id": doc_id, "scope": seen_scope, "as_of": seen_date, "body": "3000 KRW"})
                .to_string(),
        ))
    }
}

fn knowledge_world(scope: Option<&str>) -> (World, Arc<RecordingKnowledge>) {
    let mut w = World::new();
    // 2026-12-08T16:00:00Z == 2026-12-09 01:00:00 Asia/Seoul (verifies profile timezone vs UTC).
    w.clock.set(1_796_745_600);
    let mut snap = base("r1").build();
    let s = Arc::make_mut(&mut snap);
    s.timezone = "Asia/Seoul".into();
    if let Some(sc) = scope {
        s.agents
            .get_mut(&AgentId("main".into()))
            .unwrap()
            .env
            .insert("BOT_KNOWLEDGE_SCOPE".into(), sc.into());
    }
    w.publish(snap);
    let kb = Arc::new(RecordingKnowledge::default());
    w.broker = w.broker.with_knowledge(kb.clone());
    (w, kb)
}

#[test]
fn search_and_read_bind_host_scope_and_profile_local_date() {
    let (w, kb) = knowledge_world(Some("tenant-alpha"));

    let search_raw = done(w.call(
        "k1",
        "knowledge.search",
        r#"{"query":"shipping policy","kind":"policy","limit":4}"#,
    ));
    let search_val: Value = serde_json::from_str(&search_raw).unwrap();
    assert_eq!(
        search_val["hits"][0]["scope"].as_str(),
        Some("tenant-alpha")
    );
    assert_eq!(search_val["hits"][0]["as_of"].as_str(), Some("2026-12-09"));

    let read_raw = done(w.call(
        "k2",
        "knowledge.read",
        r#"{"doc_id":"policy/shipping","collection":"policies"}"#,
    ));
    let read_val: Value = serde_json::from_str(&read_raw).unwrap();
    assert_eq!(read_val["scope"].as_str(), Some("tenant-alpha"));
    assert_eq!(read_val["as_of"].as_str(), Some("2026-12-09"));

    let missing_raw = done(w.call("k3", "knowledge.read", r#"{"doc_id":"missing"}"#));
    let missing_val: Value = serde_json::from_str(&missing_raw).unwrap();
    assert_eq!(missing_val["found"].as_bool(), Some(false));

    assert_eq!(kb.searches.lock().unwrap().len(), 1);
    assert_eq!(kb.reads.lock().unwrap().len(), 2);
}

#[test]
fn rejects_model_supplied_scope_and_invalid_arguments() {
    let (w, _) = knowledge_world(Some("tenant-alpha"));
    for (tool, bad) in [
        (
            "knowledge.search",
            r#"{"query":"ship","scope":"tenant-beta"}"#,
        ),
        ("knowledge.search", r#"{"query":""}"#),
        ("knowledge.search", r#"{"query":"ship","limit":0}"#),
        ("knowledge.search", r#"{"query":"ship","limit":21}"#),
        (
            "knowledge.search",
            r#"{"query":"ship","as_of_date":"2026-12"}"#,
        ),
        ("knowledge.search", r#"{"query":"bad\u0000byte"}"#),
        ("knowledge.read", r#"{"doc_id":"p1","scope":"tenant-beta"}"#),
        ("knowledge.read", r#"{"doc_id":""}"#),
        (
            "knowledge.read",
            r#"{"doc_id":"p1","as_of_date":"not-a-date"}"#,
        ),
    ] {
        assert!(
            matches!(w.call("k-bad", tool, bad), Err(Error::Invalid)),
            "{tool} {bad}"
        );
    }
}

#[test]
fn replays_idempotently_and_reexecutes_on_revision_drift() {
    let (w, kb) = knowledge_world(Some("tenant-alpha"));
    let first = done(w.call(
        "k1",
        "knowledge.search",
        r#"{"query":"shipping","limit":5}"#,
    ));
    let replay = done(w.call(
        "k1",
        "knowledge.search",
        r#"{"limit":5,"query":"shipping"}"#,
    ));
    assert_eq!(first, replay);
    assert_eq!(kb.searches.lock().unwrap().len(), 1);
    assert!(matches!(
        w.call("k1", "knowledge.search", r#"{"query":"refund","limit":5}"#),
        Err(Error::Conflict)
    ));

    // Publish r2 changing BOT_KNOWLEDGE_SCOPE: replay must re-execute under the new scope.
    let mut snap_r2 = base("r2").build();
    let s2 = Arc::make_mut(&mut snap_r2);
    s2.timezone = "Asia/Seoul".into();
    s2.agents
        .get_mut(&AgentId("main".into()))
        .unwrap()
        .env
        .insert("BOT_KNOWLEDGE_SCOPE".into(), "tenant-beta".into());
    w.publish(snap_r2);

    let drifted = done(w.call(
        "k1",
        "knowledge.search",
        r#"{"query":"shipping","limit":5}"#,
    ));
    let val: Value = serde_json::from_str(&drifted).unwrap();
    assert_eq!(val["hits"][0]["scope"].as_str(), Some("tenant-beta"));
    assert_eq!(kb.searches.lock().unwrap().len(), 2);
}

#[test]
fn preflight_and_unconfigured_unavailable_checks() {
    let unconfigured = World::new();
    assert!(matches!(
        unconfigured.call("k0", "knowledge.search", r#"{"query":"shipping"}"#),
        Err(Error::Unavailable)
    ));

    let (w, _) = knowledge_world(None);
    let attempt = Attempt {
        profile: ProfileId("personal".into()),
        run: RunId("r1".into()),
        generation: Generation(1),
        claim: Some(w.ledger.claim_epoch("r1")),
    };
    assert_eq!(
        block_on(w.broker.refusal(
            attempt.clone(),
            ToolId("knowledge.search".into()),
            JsonPayload(r#"{"query":"shipping"}"#.into()),
        ))
        .unwrap(),
        None
    );
    assert_eq!(
        block_on(w.broker.refusal(
            attempt.clone(),
            ToolId("knowledge.search".into()),
            JsonPayload(r#"{"query":"shipping","scope":"hijack"}"#.into()),
        ))
        .unwrap(),
        Some(CliRefusal::Invalid)
    );
    assert_eq!(
        block_on(w.broker.refusal(
            attempt,
            ToolId("knowledge.read".into()),
            JsonPayload(r#"{"doc_id":""}"#.into()),
        ))
        .unwrap(),
        Some(CliRefusal::Invalid)
    );
}

#[test]
fn intake_scope_used_when_agent_unpinned_and_static_env_pin_always_wins() {
    // 1) Agent without static BOT_KNOWLEDGE_SCOPE uses authenticated intake.knowledge_scope.
    let (w_unpinned, _) = knowledge_world(None);
    let mut run = owner_run("r2", 1);
    run.intake.knowledge_scope = Some("jwt-tenant-1".into());
    w_unpinned.ledger.add_run(run);
    let res = done(block_on(w_unpinned.broker.call(ToolCall {
        attempt: Attempt {
            profile: ProfileId("personal".into()),
            run: RunId("r2".into()),
            generation: Generation(1),
            claim: Some(w_unpinned.ledger.claim_epoch("r2")),
        },
        call: CallId("c-jwt".into()),
        tool: ToolId("knowledge.search".into()),
        args: JsonPayload(r#"{"query":"shipping"}"#.into()),
    })));
    let val: Value = serde_json::from_str(&res).unwrap();
    assert_eq!(val["hits"][0]["scope"].as_str(), Some("jwt-tenant-1"));

    // 2) Agent with static BOT_KNOWLEDGE_SCOPE pin cannot be overridden by intake.knowledge_scope.
    let (w_pinned, _) = knowledge_world(Some("pinned-tenant"));
    let mut pinned_run = owner_run("r3", 1);
    pinned_run.intake.knowledge_scope = Some("jwt-other".into());
    w_pinned.ledger.add_run(pinned_run);
    let res2 = done(block_on(w_pinned.broker.call(ToolCall {
        attempt: Attempt {
            profile: ProfileId("personal".into()),
            run: RunId("r3".into()),
            generation: Generation(1),
            claim: Some(w_pinned.ledger.claim_epoch("r3")),
        },
        call: CallId("c-pin".into()),
        tool: ToolId("knowledge.search".into()),
        args: JsonPayload(r#"{"query":"shipping"}"#.into()),
    })));
    let val2: Value = serde_json::from_str(&res2).unwrap();
    assert_eq!(val2["hits"][0]["scope"].as_str(), Some("pinned-tenant"));
}
