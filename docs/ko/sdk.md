# 독립 SDK 크레이트 임베드 가이드 (`bot-guard` · `bot-knowledge`)

[English](../sdk.md) | 한국어

`bot-framework`는 프로젝트 성격에 따라 전체 제로트러스트 런타임(`bot serve`) 또는 내부 의존성이 없는 리프 크레이트만 직접 선택해 쓸 수 있는 이중 레이어 구조입니다.

## `bot serve` vs 독립 리프 크레이트 선택 기준

| 요구사항 | 권장 레이어 | 이유 |
|---|---|---|
| 실제 자격증명·사람 승인·PostgreSQL 내구성 큐·감사 체인·모델 격리가 필요한 다중 사용자 봇 | 전체 런타임 (`bot serve`) | 호스트 배관을 직접 짜지 않고 Slack·Telegram·CLI·HTTP·OpenAI 호환 엔드포인트 전반에 4대 보안 불변식을 강제합니다. |
| 고유 제어 루프·채널 UX(버스트·침묵·스트리밍·상담사 선점)·자체 DB 트랜잭션을 소유하는 도메인 특화 봇 | 독립 리프 크레이트 (`bot-guard`, `bot-knowledge`) | PostgreSQL·브로커·게이트웨이 결합 없이 결정론적 L1 하한 가드레일과 선언적 폴더 지식 커널만 직접 임베드합니다. |

## 의존성 계약

세 리프 크레이트(`bot-core`, `bot-guard`, `bot-knowledge`)는 **내부 `bot-*` 런타임 의존성이 0개**입니다.

```toml
[dependencies]
bot-guard = { git = "https://github.com/lee-lou2/bot-framework", package = "bot-guard" }
bot-knowledge = { git = "https://github.com/lee-lou2/bot-framework", package = "bot-knowledge" }
```

## `bot-guard` 임베드

`GuardConfig`(YAML 또는 Rust 구조체)로 `GuardPipeline`을 한 번 컴파일하고, `TrustedCorpus`에 신뢰 근거만 넣은 뒤 `scrub` → `check_draft_with_context` → `salvage_with_context` → fail-closed `check_pre_send`(논스 봉투 사용 시 `check_enveloped_pre_send`)를 호출합니다.

```rust
use bot_guard::{GuardConfig, GuardPipeline, PreSendVerdict, TrustedCorpus};

let pipe = GuardPipeline::compile(GuardConfig::default())?;
let mut corpus = TrustedCorpus::default();
corpus.add_trusted_doc("Standard shipping is $12.");

let scrubbed = pipe.scrub("Standard shipping is **$12**.", &[]);
match pipe.check_pre_send(&scrubbed.text, &corpus) {
    PreSendVerdict::Allow(clean) => { /* clean 전송 */ }
    PreSendVerdict::Block { fallback, violation_codes } => { /* 코드 기록 후 fallback 전송 */ }
}
```

## `bot-knowledge` 라이브 리로드 임베드

정적 코퍼스에는 `KnowledgeEngine::from_folder`를, 재시작 없이 지식 폴더를 갱신해야 하는 상주 서비스에는 `ReloadableKnowledge::open`을 사용합니다. `ReloadableKnowledge::reload_if_changed`는 폴더 콘텐츠 해시(`FolderFingerprint`)를 계산해 변경 시에만 읽기 락 밖에서 새 SQLite FTS5 사이드카를 컴파일하고, 린트·부트 검사를 통과한 경우에만 `Arc<KnowledgeEngine>`을 원자적으로 교체합니다(손상된 파일은 fail-closed로 거부되고 마지막 정상 스냅샷이 유지됩니다).

```rust
use bot_knowledge::{QueryRequest, ReloadableKnowledge};
use std::path::Path;

let kb = ReloadableKnowledge::open(Path::new("./knowledge"), Path::new("/tmp/kb-idx"), "2026-06-01", None)?;
let hits = kb.snapshot().query(&QueryRequest::new("shipping fee", "2026-06-01"))?;
let _outcome = kb.reload_if_changed("2026-06-01")?;
```

## HTTP 트리거의 구조화 가드 메타데이터

HTTP 웹훅 트리거(`/{endpoint}/...` 및 `/{endpoint}/_requests/{id}`)로 `bot serve`를 호출할 때, 가드가 활성화된 에이전트 실행은 기존 `result.text` 옆에 선택적 `result.guard` 객체를 함께 반환합니다(가드 미설정 시 생략).

```json
{
  "request_id": "req-1",
  "state": "succeeded",
  "result": {
    "text": "Standard shipping is $12.",
    "guard": {
      "outcome": "ok",
      "reviewer": "passed"
    }
  }
}
```

`guard.outcome`은 PII 없는 고정 어휘(`ok`, `rewritten_ok`, `reviewer_revised_ok`, `input_routed`, `blocked`)를 사용하며, 필요 시 `route_code`, `codes`, `reviewer`(`passed`, `revised`, `abstained`, `failed_open`, `circuit_open`, `failed_closed`), `envelope_stripped`를 포함합니다.

관련 문서: [아키텍처](architecture.md) · [가드레일](guardrails.md) · [선언적 지식](knowledge.md) · [게이트웨이](gateway.md) · [설계 배경](why.md)
