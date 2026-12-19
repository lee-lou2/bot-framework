# 선언적 지식 (`bot-knowledge`)

[English](../knowledge.md) | 한국어

프로필 또는 에이전트 범위의 선택적 `knowledge/knowledge.yaml` 폴더는 단순 어휘 파일 매칭을 대체하며, `HostKnowledge`(`crates/bot-cli/src/serve/knowledge.rs`)가 `bot_core::knowledge::KnowledgePort`를 통해 내부 크레이트 의존성이 없는 결정론적 지식 커널(`bot-knowledge`)을 연결합니다.

## 폴더 구조와 활성화

프로필 루트 또는 에이전트 폴더(`agents/<name>/knowledge/`)에 `knowledge/knowledge.yaml`(및 선택적 `knowledge/GUIDE.md`)을 배치합니다. 해당 에이전트에 에이전트 수준 `knowledge.yaml`이 있으면 프로필 수준 폴더보다 우선하며, `knowledge.yaml`이 없는 프로필은 기존 일반 `knowledge/*.md`/`.txt` 어휘 검색(요청당 최대 8개 문서 / 32 KiB)을 유지합니다.

```text
profiles/support/knowledge/
  knowledge.yaml          # 컬렉션, 전략, 스코프 정책을 선언하는 매니페스트
  GUIDE.md                # ## Knowledge Guide에 주입되는 선택적 탐색·정책 가이드
  policies/*.md           # 예: inline_cached 정책 문서
  catalog/*.md            # 예: indexed_graph 문서 + 선택적 JSONL 카탈로그
```

- **오프라인 린트 (`bot validate`):** 엄격한 YAML 1.2 파서(중복 키·앵커·별칭·멀티문서 거부)로 `knowledge.yaml`과 문서 프론트매터를 파싱하고, 프로필 로컬 날짜 기준으로 부트 린트 규칙을 검사하며 디스크에 아무것도 쓰지 않습니다.
- **부트 사이드카 (`bot serve`) 및 라이브 리로드 (`ReloadableKnowledge`):** `bot serve`는 읽기 전용 SQLite FTS5 사이드카 인덱스(`PRAGMA journal_mode = OFF`)를 `$BOT_INSTALLS/knowledge/`(미설정 시 프로세스별 임시 디렉터리)에 컴파일해 프로필 소스 디렉터리를 깨끗하게 유지합니다. 독립 Rust 임베더는 `ReloadableKnowledge`(`crates/bot-knowledge/src/reload.rs`)로 재시작 없이 콘텐츠 해시 기반 원자적 핫 리로드를 수행할 수 있습니다.

## `knowledge.yaml` 매니페스트 레퍼런스

| 필드 | 기본값 | 계약 |
|---|---|---|
| `version` | *(필수)* | 매니페스트 버전(`1`). |
| `guide_path` | `"GUIDE.md"` | `## Knowledge Guide`에 주입할 가이드 마크다운의 상대 경로. |
| `collections[].id` | *(필수)* | 고유 컬렉션 식별자. |
| `collections[].path` | *(필수)* | 마크다운/JSONL 파일이 위치한 `knowledge/` 내부 상대 경로. |
| `collections[].strategy` | `auto` | `auto`, `inline_cached`, `indexed_graph`, `decision_tree`, `synced_source` 중 하나. `auto`는 활성 코퍼스 추정 토큰(`ceil(chars * 0.95)`)이 `<= inline_token_limit`이면 `inline_cached`, 초과하면 `indexed_graph`로 해석합니다. |
| `collections[].authority` | `policy` | 충돌 해결 우선순위 등급: `canonical` > `policy` > `faq` > `mirror` (`source_of_truth`/`sot`, `curated`/`playbook`, `qa`, `reference_mirror` 별칭 허용). |
| `collections[].scope_policy` | `{mode: unscoped}` | `mode: unscoped` 또는 `mode: required`(선택적 `field` 기본값 `"scope"`, `allowed` 목록). 네 가지 전략 모두에 일관되게 강제됩니다. |
| `collections[].inline_token_limit` | `25000` | `strategy: auto`가 `inline_cached`에서 `indexed_graph`로 전환되는 추정 토큰 임계치. |
| `collections[].relation_hops` | `2` | 지배 관계 탐색 깊이(`1..=2` 홉). |
| `collections[].on_expired` | `exclude` | `exclude`(린트 경고 후 조회 시 만료된 활성 문서 제외) 또는 `reject_boot`(`valid_until`이 지난 활성 문서가 있으면 검증·부트 거부). |
| `collections[].jsonl_catalogs` | `[]` | `id`/`sku` 기준으로 병합하는 선택적 JSONL 카탈로그 파일 목록(별칭·SKU·요약 보강). |
| `collections[].tree_nodes_path`, `tree_items_path` | `null` | `decision_tree` 컬렉션용 노드·항목 파일 경로. |
| `collections[].kind_default` | `null` | 프론트매터에 `kind`가 생략되었을 때의 기본 문서 종류. |

## 전략과 런타임 조회

| 전략 | 저장소 및 프롬프트 주입 | 도구 노출 및 동작 |
|---|---|---|
| `inline_cached` | 활성 상태이고 스코프가 일치하는 문서를 정적 `## Knowledge` 프롬프트 접두사에 사전 렌더링합니다(프롬프트 캐시 친화적). 가장 빠른 `valid_until`을 추적해 날짜가 지나면 자동 재컴파일합니다. | 모든 컬렉션이 `inline_cached`이면 검색 도구를 노출하지 않습니다. 전체 인라인 본문은 자동으로 `GuardEvidence.trusted_docs`에 공급됩니다. |
| `indexed_graph` | 원자적으로 생성된 읽기 전용 SQLite FTS5 사이드카(`Unicode NFKC` + 한국어 바이그램 + 축약 SKU/별칭 키 + 실체화된 1~2홉 관계 그래프). | 브로커를 통해 `knowledge.search`와 `knowledge.read`를 노출합니다. |
| `decision_tree` | 결정론적 점수화 또는 선택적 `DecisionOracle`로 조회하는 계층형 노드/항목 코퍼스. | `knowledge.search`와 `knowledge.read`를 노출하며, 신뢰도가 낮거나 오라클을 사용할 수 없으면 깔끔하게 기권(`abstained: true`)합니다. |
| `synced_source` | 낙관적 락 동기화 메타데이터(`source_system`, `remote_id`, `remote_hash`, `etag`, `synced_at`)와 함께 색인된 외부 미러 코퍼스. | `knowledge.search`와 `knowledge.read`를 노출하며 `authority` 충돌 해결 규칙을 따라 `mirror`가 `policy`나 `canonical`을 덮어쓰지 못합니다. |

- **스니펫 절단(1,000자):** `indexed_graph`, `inline_cached`, `decision_tree`의 검색 결과는 **1,000자**에서 절단하며, 잘렸을 때 명시적 `...[truncated; call knowledge.read for full text]` 마커를 붙여(지배 관계 발췌는 600자) 모델이 잘린 정책·안전 발췌를 전체 문서로 오해하지 않도록 합니다.
- **컬렉션 간 권한과 충돌:** 여러 컬렉션에서 일치 항목이 반환되면 `KnowledgeEngine`은 `canonical` > `policy` > `faq` > `mirror` 순으로 엄격히 우선순위를 적용하고 `conflicts`와 `authority_note` 메타데이터를 함께 반환합니다.

## 문서 프론트매터, 유효기간, 관계

컬렉션 내부의 마크다운 파일은 선택적 `---` 구분 엄격 YAML 1.2 프론트매터를 지원합니다.

| 키 | 동작 |
|---|---|
| `id`(또는 `slug`), `kind`, `title`(또는 `name`), `category`, `summary` | 문서 식별자와 메타데이터(`id`에 콜론이 없으면 `<kind>:` 접두사를 붙이며 `title`은 첫 헤딩 또는 파일명으로 대체). |
| `status`, `valid_from`, `valid_until` | 포함 범위 `YYYY-MM-DD` 기준 유효시점 판정: `active`, `draft`, `deprecated`, `upcoming`, `expired`. 초안·폐기·예정·만료 문서는 활성 인라인 팩이나 기본 활성 검색 결과에 절대 나타나지 않습니다. |
| `scope`(또는 `scope_policy.field`) | 호스트가 도출한 요청 스코프와 fail-closed로 대조하는 테넌트/워크스페이스 스코프 문자열. |
| `authority` | 선택적 문서별 등급 재정의(`canonical`, `policy`, `faq`, `mirror`; `mirror`/`reference_mirror` 카테고리나 `policy:mirror-*` ID는 강제로 `mirror` 분류). |
| `sku`, `aliases`, `keywords` | 공백·하이픈을 제거한 정규화 키로 정확한 SKU/별칭 조회에 색인됩니다. |
| `overrides`, `modifies`, `modified_by`, `exceptions`, `applies_to`, `related`, `policy_ref` | 타입 지정 관계 간선(`shipping_policy`/`return_policy` 단축 키 및 본문 `[[wikilink]]` 또는 상대 `./*.md` 링크 포함). 지배 간선(`overrides`, `modifies`, `modified_by`, `exceptions`)은 1~2홉 탐색해 `knowledge.search` 히트와 `knowledge.read` 결과 모두에 첨부됩니다. |

## 호스트 도출 스코프 격리

모델은 `scope`를 직접 전달하거나 재정의할 수 없습니다. 워커 컨텍스트 조립(`crates/bot-runtime/src/worker/agent.rs`)과 브로커 도구 디스패치(`crates/bot-broker/src/service/knowledge.rs`) 모두 호스트에서 유효 스코프를 엄격히 도출합니다.

1. 에이전트 `env.yaml`의 정적 `BOT_KNOWLEDGE_SCOPE`가 설정되어 있으면 최우선 적용됩니다(인바운드 클레임으로 덮어쓸 수 없음).
2. 그 외에는 HS256 서명 HTTP 웹훅 JWT의 `bot_scope` 클레임에서 영속화된 `knowledge_scope`를 사용합니다(`crates/bot-store/migrations/0032_knowledge_scope.sql`, 위임된 자식 실행에도 상속).
3. `scope_policy: {mode: required}` 컬렉션은 스코프가 없거나 `allowed` 밖이면 fail-closed로 거부(`KnowledgeError::ScopeDenied` → `Error::Denied`)하며, 스코프 없는 조회는 스코프 지정 문서를 절대 보지 못합니다.

## 부트 린트 코드

| 코드 | 심각도 | 의미 |
|---|---|---|
| `INVALID_YAML` | 오류 | 잘못된 매니페스트, 프론트매터, 또는 JSONL 레코드. |
| `DUPLICATE_DOC_ID` | 오류 | 두 문서가 동일한 정규 `id`를 사용함. |
| `MISSING_SCOPE`, `INVALID_SCOPE` | 오류 | `scope_policy.mode: required` 컬렉션의 문서에 스코프가 없거나 `allowed` 밖의 값을 사용함. |
| `BROKEN_LINK_REF` | 오류 | 활성 문서가 존재하지 않는 관계 대상을 참조함. |
| `EXPIRED_ACTIVE_DOC` | 경고 / 오류 | `status: active` 문서의 `valid_until < as_of_date`(`on_expired: reject_boot`이면 오류). |
| `EXPIRED_LINK_REF`, `CROSS_COLLECTION_CONFLICT`, `STRATEGY_TRANSITION_CLIFF`, `MISSING_GUIDE` | 경고 | 활성 문서가 만료 문서를 참조함, 컬렉션 간 충돌 감지, `auto` 컬렉션이 토큰 임계치에 근접함, 또는 `GUIDE.md` 누락. |

관련 문서: [프로필 명세](profile-spec.md) · [아키텍처](architecture.md) · [MCP 도구](plugins.md) · [가드레일](guardrails.md) · [보안](security.md)
