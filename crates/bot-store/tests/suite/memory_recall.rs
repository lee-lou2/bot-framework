//! Turn-start recall quality over a realistic set of Korean team notes: what a question should bring back, and what a greeting or a command should not.

use crate::support::*;
use bot_core::{
    memory::{MAX_MEMORY_LIST, MAX_MEMORY_QUERY_BYTES, MemoryQuery},
    state::{ConversationKind, RunContext},
};

const FACTS: [&str; 26] = [
    "팀 워크숍은 1월 23일 강릉에서 한다",
    "유튜브 촬영은 매주 수요일 오후 2시다",
    "편집자 마감은 금요일 저녁이다",
    "블로그 글은 화요일과 목요일에 발행한다",
    "세무사 미팅은 매월 10일이다",
    "복사기 토너는 3층 창고에 있다",
    "강의 대관은 서울역 근처 공유 회의실을 쓴다",
    "멤버십 월간 리포트는 매월 5일에 발송한다",
    "상담방 점검은 매일 아침 9시에 한다",
    "다음 오프라인 모임 정원은 40명이다",
    "촬영용 마이크는 편집 담당이 챙긴다",
    "썸네일은 노란 배경을 선호한다",
    "상담 예약 링크는 매주 일요일에 갱신한다",
    "법인카드 결제일은 25일이다",
    "팀 회식은 고깃집보다 횟집을 선호한다",
    "내 점심은 주로 샐러드다",
    "주차는 지하 4층에 한다",
    "홈페이지 배너는 격주 월요일에 교체한다",
    "신규 회원 환영 메시지는 상담 담당이 보낸다",
    "환불 문의는 상담 담당이 먼저 응대한다",
    "분기 리포트 검수는 재무 담당이 한다",
    "출장 교통편은 KTX를 우선한다",
    "간식 주문은 수요일에 한다",
    "대표 휴가는 2월 둘째 주다",
    "외주 디자이너 정산은 말일이다",
    "사무실은 7층이다",
];

/// `(question, index of the note that answers it)`.
const ASKS: [(&str, usize); 13] = [
    ("워크숍 언제 어디였지?", 0),
    ("촬영하는 날이 언제더라?", 1),
    ("장비 중에 마이크 누가 챙기지?", 10),
    ("환불 문의 들어오면 누가 먼저 봐?", 19),
    ("회식 장소 취향 뭐였지?", 14),
    ("차 어디에 대야 해?", 16),
    ("법인카드 돈 나가는 날이 며칠이야?", 13),
    ("새로 들어온 분께 인사는 누가 보내?", 18),
    ("월간 리포트 언제 보내?", 7),
    ("사장님 언제 쉬셔?", 23),
    ("토너 어디 있어?", 5),
    ("먹을 거 주문하는 요일이 언제야?", 22),
    (
        "음 있잖아 아까부터 계속 궁금했던 건데 혹시 말이야 사무실이 몇 층이었더라?",
        25,
    ),
];

const UNRELATED: [&str; 24] = [
    "안녕하세요",
    "좋은 아침이에요",
    "수고했어요",
    "고마워!",
    "오늘 뭐 해?",
    "지금 몇 시야?",
    "이 글 발송해줘",
    "발송해줘",
    "#Q-268 초안 발송해줘",
    "이대로 보내 줘",
    "초안 다시 써 줘",
    "더 짧게 고쳐줘",
    "오늘 저녁 뭐 먹지?",
    "요즘 부동산 분위기 어때?",
    "전세 낀 매물 계약할 때 뭐 조심해야 해?",
    "그거 말고 다른 거 알려줘",
    "이 내용 요약해 줘",
    "방금 말한 거 다시 설명해 줘",
    "84제곱미터는 몇 평이야?",
    "대출 규제 앞으로 어떻게 될까?",
    "서울에서 제일 비싼 동네가 어디야?",
    "유튜브 조회수 제일 높은 영상 뭐야?",
    "회원 몇 명이야?",
    "이 글 지워줘",
];

/// What the worker puts in front of the model when no embedder is configured: a query at the length cap that keeps
/// both ends of a long message, and at most 16 notes.
async fn recall(db: &TestDb, run: &RunContext, message: &str) -> Vec<String> {
    let mut query = message.to_owned();
    if query.len() > MAX_MEMORY_QUERY_BYTES {
        let half = MAX_MEMORY_QUERY_BYTES / 2;
        let head = message.floor_char_boundary(half - 1);
        let tail = message.ceil_char_boundary(message.len() - half);
        query = format!("{} {}", &message[..head], &message[tail..]);
    }
    texts(db, run, &query).await.into_iter().take(16).collect()
}

/// A pasted paragraph longer than the query cap, with the actual question at its end.
fn long_message() -> String {
    let filler = "지난 회의에서 나온 이야기를 그대로 옮겨 둔 긴 글입니다. ".repeat(20);
    assert!(filler.len() > MAX_MEMORY_QUERY_BYTES);
    format!("{filler}그래서 말인데 워크숍 장소 어디였지?")
}

#[tokio::test]
async fn recall_finds_what_is_asked_and_leaves_small_talk_and_commands_alone() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = run_in(&db, "r", "local:owner", ConversationKind::Cli).await;
    for fact in FACTS {
        create(&db, &run, fact).await;
    }
    let (mut found, mut extra, mut missed) = (0, 0, Vec::new());
    for (question, answer) in ASKS {
        let hits = recall(&db, &run, question).await;
        if hits.iter().any(|h| h == FACTS[answer]) {
            found += 1;
            extra += hits.len() - 1;
        } else {
            missed.push(question);
            extra += hits.len();
        }
    }
    let (mut disturbed, mut noise, mut noisy) = (0, 0, Vec::new());
    for question in UNRELATED {
        let hits = recall(&db, &run, question).await;
        if !hits.is_empty() {
            disturbed += 1;
            noise += hits.len();
            noisy.push(format!("{question} ({})", hits.len()));
        }
    }
    let long = long_message();
    let long_found = recall(&db, &run, &long).await.iter().any(|h| h == FACTS[0]);
    println!(
        "asked: {found}/{} found, {extra} extra notes; missed {missed:?}",
        ASKS.len()
    );
    println!(
        "unrelated: {disturbed}/{} brought notes back, {noise} notes; {noisy:?}",
        UNRELATED.len()
    );
    println!("long message: found = {long_found}");
    // The three misses share no word with their note (a one-letter noun, and two paraphrases), and the four
    // unrelated questions that bring a note back share a topic word with it.
    assert_eq!(missed, [ASKS[5].0, ASKS[7].0, ASKS[9].0]);
    assert!(extra <= 2, "{extra}");
    assert!(noise <= 4, "{noisy:?}");
    assert!(long_found);
}

#[tokio::test]
async fn an_empty_query_lists_the_newest_notes_past_the_ranked_cap() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let run = run_in(&db, "r", "local:owner", ConversationKind::Cli).await;
    for n in 0..55 {
        create(&db, &run, &format!("note {n:02}")).await;
    }
    let listed = memories(&db)
        .search_hybrid(
            run.attempt.clone(),
            MemoryQuery {
                text: String::new(),
                embedding: None,
                limit: MAX_MEMORY_LIST as u32 + 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.len(), MAX_MEMORY_LIST + 1);
    assert_eq!(listed[0].text, "note 54");
    assert_eq!(texts(&db, &run, "note").await.len(), 16);
}
