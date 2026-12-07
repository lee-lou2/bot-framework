//! Regression test: hybrid search must recall unembedded/edited rows via lexical fallback without false taint.

use crate::support::*;
use bot_core::{
    builtin::{MEMORY_SAVE_TOOL, REVISION},
    id::*,
    ledger::{CallLedger, StartCall},
    memory::{
        DEFAULT_EMBEDDING_DIMENSIONS, MemoryEmbedding, MemoryKind, MemoryQuery, MemorySave,
        save_seal,
    },
    state::*,
};

const MODEL: &str = "gemini-embedding-2";
const DIM: usize = DEFAULT_EMBEDDING_DIMENSIONS as usize;

fn basis_vec(axis: usize) -> MemoryEmbedding {
    let mut vals = vec![0.0f32; DIM];
    vals[axis % DIM] = 1.0;
    MemoryEmbedding::normalize(MODEL, vals).expect("unit vector")
}

#[tokio::test]
async fn hybrid_search_recalls_unembedded_rows_via_lexical_fallback_without_false_taint() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let setup = run_in(&db, "cli-unemb-setup", OWNER, ConversationKind::Cli).await;
    let ledger: &dyn CallLedger = &db.store;

    // Seed 7 embedded rows (activating `use_dense == true` and z-score sample >= 6).
    for (idx, body) in [
        "평일 점심은 라멘을 선호한다.",
        "배포 창구는 화요일 오전이다.",
        "회의는 30분 단위로 잡는다.",
        "코드 리뷰는 24시간 내에 한다.",
        "에스프레소는 디카페인으로 마신다.",
        "주간 리포트는 금요일 오후에 낸다.",
        "알림은 슬랙 DM으로만 받는다.",
    ]
    .into_iter()
    .enumerate()
    {
        let spec = MemorySave {
            text: body.into(),
            kind: MemoryKind::Fact,
            supersedes: None,
            embedding: Some(basis_vec(idx + 1)),
        };
        let call = format!("emb-{idx}");
        let (_, sha) = save_seal(&spec.text, spec.kind, None).unwrap();
        ledger
            .begin(
                setup.attempt.clone(),
                CallId(call.clone()),
                ToolId(MEMORY_SAVE_TOOL.into()),
                sha,
            )
            .await
            .unwrap();
        memories(&db)
            .save(
                StartCall {
                    checked_revision: Revision("r1".into()),
                    risk: Risk::Write,
                    tool_revision: Revision(REVISION.into()),
                    attempt: setup.attempt.clone(),
                    call: CallId(call.clone()),
                    approval: None,
                    private_recall: false,
                    owner: format!("test.{call}"),
                },
                spec,
            )
            .await
            .unwrap();
    }

    // Seed 1 freshly-saved unembedded row (`embedding: None`).
    let unemb = MemorySave {
        text: "매주 금요일 저녁 테니스 레슨이 있다.".into(),
        kind: MemoryKind::Fact,
        supersedes: None,
        embedding: None,
    };
    let (_, sha) = save_seal(&unemb.text, unemb.kind, None).unwrap();
    ledger
        .begin(
            setup.attempt.clone(),
            CallId("unemb-0".into()),
            ToolId(MEMORY_SAVE_TOOL.into()),
            sha,
        )
        .await
        .unwrap();
    memories(&db)
        .save(
            StartCall {
                checked_revision: Revision("r1".into()),
                risk: Risk::Write,
                tool_revision: Revision(REVISION.into()),
                attempt: setup.attempt.clone(),
                call: CallId("unemb-0".into()),
                approval: None,
                private_recall: false,
                owner: "test.unemb".into(),
            },
            unemb,
        )
        .await
        .unwrap();

    // Query with an unrelated embedding vector (`axis = 999`) matching the unembedded row lexically.
    let q_hit = run_in(&db, "cli-unemb-hit", OWNER, ConversationKind::Cli).await;
    let hits = memories(&db)
        .search_hybrid(
            q_hit.attempt.clone(),
            MemoryQuery {
                text: "테니스 레슨 언제야".into(),
                embedding: Some(basis_vec(999)),
                limit: 8,
            },
        )
        .await
        .unwrap();
    assert!(
        hits.iter().any(|h| h.text.contains("테니스")),
        "unembedded row must still be recalled when use_dense is true: {hits:?}"
    );

    // Unrelated query must return empty and leave `private_memory_read == false`.
    let q_miss = run_in(&db, "cli-unemb-miss", OWNER, ConversationKind::Cli).await;
    let misses = memories(&db)
        .search_hybrid(
            q_miss.attempt.clone(),
            MemoryQuery {
                text: "오늘 날씨 알려줘".into(),
                embedding: Some(basis_vec(888)),
                limit: 8,
            },
        )
        .await
        .unwrap();
    assert!(
        misses.is_empty(),
        "unrelated query must abstain: {misses:?}"
    );
    assert!(
        !db.scalar::<bool>(&format!(
            "select private_memory_read from bot_runs where id = '{}'",
            q_miss.attempt.run.0
        ))
        .await
    );
}
