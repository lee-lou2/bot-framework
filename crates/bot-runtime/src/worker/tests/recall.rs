//! What the worker recalls before a model turn: the ranked lookup for the question, and the requester's own standing preferences.

use super::fakes::*;
use crate::context::MAX_MEMORY_ITEMS;
use crate::worker::Outcome;
use bot_core::{
    command::{JsonPayload, MemoryHit, Target},
    id::{AgentId, MemoryId},
    memory::MAX_MEMORY_QUERY_BYTES,
    state::{RunContext, Visibility},
};
use serde_json::json;

fn said(run: &str, text: &str) -> RunContext {
    let mut ctx = agent_run(run);
    ctx.work.target = Target::Agent {
        agent: AgentId("main".into()),
        instruction: String::new(),
    };
    ctx.work.input = JsonPayload(json!({ "text": text }).to_string());
    ctx
}

#[tokio::test]
async fn recall_without_an_embedder_ranks_notes_against_the_whole_question() {
    let r = rig(ScriptedModel::new(vec![say("Okay")]));
    let run = said("r1", "워크숍 언제였지?");
    assert_eq!(r.worker.execute(run).await, Outcome::Succeeded);
    let asked = lock(&r.memory.asked);
    assert_eq!(asked.len(), 1);
    assert!(asked[0].embedding.is_none());
    assert_eq!(asked[0].text, "워크숍 언제였지?");
    assert_eq!(asked[0].limit, MAX_MEMORY_ITEMS as u32);
}

#[tokio::test]
async fn a_message_without_words_recalls_nothing_and_a_long_one_keeps_both_ends() {
    let r = rig(ScriptedModel::new(vec![say("Okay")]));
    assert_eq!(r.worker.execute(said("r1", "")).await, Outcome::Succeeded);
    assert!(lock(&r.memory.asked).is_empty());

    let r = rig(ScriptedModel::new(vec![say("Okay")]));
    let long = format!("FIRST {} LAST", "가".repeat(600));
    assert_eq!(
        r.worker.execute(said("r2", &long)).await,
        Outcome::Succeeded
    );
    let asked = lock(&r.memory.asked);
    let text = &asked[0].text;
    assert!(text.len() <= MAX_MEMORY_QUERY_BYTES);
    assert!(
        text.starts_with("FIRST") && text.ends_with("LAST"),
        "{text}"
    );
}

#[tokio::test]
async fn standing_preferences_reach_the_model_ahead_of_the_question() {
    let model = ScriptedModel::new(vec![say("Okay")]);
    let r = rig(model.clone());
    lock(&r.memory.preferred).push(MemoryHit {
        id: MemoryId("p1".into()),
        visibility: Visibility::Private,
        text: "Answer in Korean".into(),
        saved: std::time::UNIX_EPOCH,
    });
    assert_eq!(r.worker.execute(said("r1", "hi")).await, Outcome::Succeeded);
    let request = model.requests().remove(0);
    let block = &request.conversation[request.conversation.len() - 2];
    assert!(block.text.contains("Answer in Korean"), "{:?}", block.text);
    assert!(request.system.contains("## Saved Preferences"));
}
