# 결정론적 L1 가드레일 (`bot-guard`)

[English](../guardrails.md) | 한국어

프로필 또는 에이전트 범위의 선택적 `guard.yaml` 파일은 `HostGuard`(`crates/bot-cli/src/serve/guard_port.rs`)가 `bot_core::guard::GuardPort`를 통해 연결하는 결정론적·도메인 중립 L1 하한 가드레일 파이프라인(`bot-guard`, 내부 크레이트 의존성 없음)을 활성화합니다.

## 활성화와 이중 지점 워커 루프

프로필 루트(`profiles/<id>/guard.yaml`) 또는 에이전트 폴더(`agents/<name>/guard.yaml`, 에이전트 수준이 프로필 수준보다 우선)에 `guard.yaml`을 배치합니다. `bot validate`는 엄격한 YAML 1.2 파서로 모든 `guard.yaml`을 오프라인에서 파싱·컴파일하며, `bot serve`는 시작 시 한 번 컴파일합니다.

`(profile, agent)`에 가드가 활성화되어 있으면 워커는 최종 응답을 커밋하기 전에 `Worker::guard_reply`(`crates/bot-runtime/src/worker/guard.rs`)를 실행합니다.

1. **신뢰 출처 전용 근거:** 검증된 지식 문서(`trusted_docs`)와 완료된 도구 결과(`trusted_tool_results`, 직접 API 러너의 단계 교환 및 VM CLI 러너의 호스트 `CallLedger` 완료 결과 포함)만으로 `GuardEvidence`를 구성하며, 최근 어시스턴트 턴과 비신뢰 고객 발화(`user_messages`)를 엄격히 분리합니다.
2. **검증 전 정제 (`scrub`):** 선택적으로 가벼운 인라인 마크다운(`**bold**`, `` `code` ``, `# ` 제목)을 제거하면서 펜스 코드 블록·표는 구조 검사를 위해 보존하고, `\n\n` 다중 말풍선 구분을 유지하며, 근접 중복 문장(`trigram_jaccard >= near_dup_jaccard`**이면서** URL·숫자·식별자까지 같은 문장이므로 `Ticket 101 …`과 `Ticket 102 …`은 둘 다 남음)을 제거합니다. 그 밖의 글자는 원문 그대로 두고(줄 앞뒤 공백만 정리), URL은 `?`·`!`·`.`에서 절대 나누지 않습니다.
3. **초안 평가 (`check_draft`):** 우회 방지 정규화(NFKC, 제로폭·양방향 제어문자 제거, 키릴/그리스 유사문자 폴딩, 공백 축약)를 수행한 뒤 PII/시크릿, 내부 유출, 신뢰 출처 전용 팩트, 링크, 절 단위 정규식 정책, 구조를 스캔합니다.
4. **도구 없는 1회 유도 재작성:** 단계 실행 러너에서 `check_draft`가 실패하면 워커는 `tools: []` 상태로 PII가 없는 고정 위반 코드와 힌트만 주입해 최대 **1회** 재작성 턴을 실행하고(중복 도구 부작용 0건 보장), 다시 정제·검증합니다.
5. **문장 구제 (`salvage`):** `hard` 위반이 **0건**(`salvageable` 이슈만 존재)일 때만 위반 문장을 제거하고 남은 메시지가 깨끗하게 재검증을 통과할 때 채택합니다. 한 문단으로 합쳐야만 `structure` 한도를 지키는 경우가 아니면 원래 줄바꿈을 유지합니다.
6. **Fail-closed 전송 전 게이트 (`check_pre_send`):** 응답 커밋 직전에 모든 검사를 다시 실행합니다. 실패가 남으면 외부 출력 텍스트를 `fallback_message`로 치환하고 PII가 없는 `worker.guard` 스팬 속성(`bot.guard.outcome`: `ok` / `rewritten_ok` / `blocked`, `bot.guard.codes`)만 기록합니다. 차단된 답에는 그 실행의 도구 그림도 보내지 않습니다(차단된 하위 실행의 그림은 버립니다).

## `guard.yaml` 설정 레퍼런스

| 섹션 / 키 | 기본값 | 동작 |
|---|---|---|
| `strip_mild_markdown` | `false` | 구조 검사 전 `scrub` 단계에서 인라인 굵게, 인라인 코드, `# ` 제목을 결정론적으로 제거합니다. |
| `structured_output` | `false` | JSON·YAML 등 구조화 출력이 깨지지 않도록 `scrub`(마크다운 제거·문장 중복 제거), `repeat_sentence`·`near_duplicate_reply` 검사, 줄 제거 `salvage`를 생략하고 원문을 보존합니다. |
| `envelope_namespace` | `null` | 옵트인 실행별 논스 봉투 네임스페이스(`<{ns}-internal-{nonce}>` / `<{ns}-customer-{nonce}>`). 설정 시 워커가 16자리 16진 논스를 주입하고 L1 검사 전에 내부 추론을 제거하며, 태그 누락·중복·겹침·외부 태그 유출 시 fail-closed로 차단합니다(`envelope_invalid` / `envelope_foreign_tag`). |
| `fallback_message` | `"We are checking the exact details and will follow up shortly."` | `check_pre_send`가 초안을 차단할 때 fail-closed로 반환하는 안전 문구. |
| `pii` | *(모든 검사 활성)* | `literal_secrets`(`>= 8`자), `check_bearer_tokens`(`Bearer`, `sk`/`pk`/`xoxb`/`ghp`/`AIza` 등), `check_payment_cards`(Luhn 검증 13~19자리), `check_email`, `check_phone`, `extra_patterns`(`{code, pattern, severity, rewrite_hint}`), `known_allowed_values`(근거 차감 허용). |
| `leaks` | *(아래 기본값)* | `forbidden_tags`(기본 `system`, `tool_call`, `tool_result`, `function_calls`, `antml`), `tool_names`, `model_names`, `staff_names`, `internal_terms`(기본 `system prompt`, `시스템 프롬프트`), `id_patterns`, `check_raw_json`(`true`), `check_iso_timestamp`(`true`), `check_template_placeholders`(`true`, `{{...}}`). |
| `facts` | `check_currency: true`, `allow_derived_arithmetic: true` | `TrustedCorpus` 기준 근거 검증기: `check_currency`(한국어 복합 원화 단위 `조`/`억`/`만`/`천`/`백` 포함), `allow_derived_arithmetic`(신뢰 금액 간 1단계 `a + b` / `|a - b|`), `allow_ratio_arithmetic`(`false`, 신뢰 `%` 토큰·비율 JSON 필드의 1단계 비율 계산 옵트인), `allow_user_stated_currency`(`false`), `check_periods`(`false`), `check_numbers`(`false`, `min_digits: 2`), `exempt_numbers`, `untrusted_injection_texts`(비신뢰 텍스트에만 존재하는 `>= 4`자리 숫자를 되풀이하면 `tainted_injection_compliance`). |
| `links` | `allow_grounded_urls: true` | `allowed_host_suffixes`(정확한 호스트 또는 서브도메인 접미사), `allow_grounded_urls`(`TrustedCorpus`에 원문으로 존재하는 URL 허용), `forbid_all_links`(`false`, 허용 목록과 무관하게 모든 URL 차단). 기형·제어문자 URL 거부. |
| `structure` | `min_target_script_ratio: 0.55`, `check_duplicates: true`, `near_dup_jaccard: 0.78` | `max_bubbles`(`\n\n` 기준 분할), `max_chars`, `max_sentences`, `forbid_markdown_tables_fences`(`false`), `max_list_items`, `target_script`(`hangul` 또는 `latin`), `min_target_script_ratio`, `forbid_foreign_scripts`(`false`, 라틴 브랜드명은 유지하면서 히라가나·가타카나·한자·키릴·아랍 등 외국 문자 혼입을 하드 차단), `check_duplicates`(`true`; `false`로 설정하면 JSON 전용 `structured_output`을 켜지 않고도 근접 중복 제거, `repeat_sentence`, `near_duplicate_reply` 검사를 건너뛰어 일반 문장 재작성을 유지), `near_dup_jaccard`(이름처럼 일반 단어만 다른 줄까지 남기려면 값을 올림), `recent_bot_turns`, `answered_slot_patterns`(`repeat_question`). |
| `patterns[]` | `[]` | 절 단위 선언적 정규식 규칙: `code`, `severity`(`hard` / `salvageable` / `warn`), `pattern`, `after_neg`(일치 뒤 거절 창), `before_cond`(일치 앞 조건부 창), `safe_context`(문장 전체 예외), `window_chars`(`40`, `8..=200` 범위 제한), `rewrite_hint`. |
| `input_routes[]` | `[]` | 모델 호출 전에 정규화된 사용자 입력으로 평가하는 결정론적 사전 라우트: `code`, `pattern`, 선택 `exclude_pattern`, `response`. 첫 일치가 `response`를 즉시 커밋합니다(`bot.guard.outcome = "input_routed"`). |
| `required_rules[]` | `[]` | 조건부 필수 고지 규칙: `code`, `severity`, `when_input` / `when_draft`(하나 이상 필수), `require_pattern`, 선택 `safe_context`, `rewrite_hint`. 트리거가 일치하면 필수 안내 문구 포함을 강제합니다. |
| `reviewer` | `mode: off` | L1 통과 후 실행하는 선택적 교차 계열 L2 근거 리뷰어: `mode`(`off` / `risk` / `always`), `model`(`host.json` `models.<profile>` 대조 검증), `risk_input_pattern`, `risk_draft_pattern`, `trigger_on_tool_calls`, `instructions`, `timeout_secs`(기본 `30`, `5..=120` 제한), `on_error`(`fail_open` 기본 / `abstain` / `fail_closed`). 수정안은 반드시 L1 정제·구제·`check_pre_send`를 다시 통과하며, 연속 3회 일시 실패 시 60초 회로차단기가 열리고 `on_error` 정책을 따릅니다. |

## 금액 근거 검증과 보상 약속 차단

- **신뢰 출처 전용 기본값:** `facts.check_currency: true`(기본)와 `allow_user_stated_currency: false`에서는 응답의 모든 금액(`32만 7천원`, `32만 7,000원`, `1억 2천만원` 등 한국어 복합 단위 포함)이 신뢰 문서, 검증된 도구 결과, `exempt_numbers`, 또는 신뢰 금액 간 정확한 1단계 산술(`allow_derived_arithmetic: true`일 때)과 일치해야 합니다. 스케일 단위가 붙은 금액은 정규화된 정수값으로만 대조해 작은 수량(예: `5`일)이 `5만원`을 오통과시키지 않습니다.
- **비율 계산 옵트인 (`allow_ratio_arithmetic: true`):** 커미션·할인율 계산이 필요한 커머스 봇용 옵션입니다(`129,000 × 15% = 19,350`). `TrustedCorpus`의 명시적 `%` 표기나 비율 JSON 필드로 계산한 1단계 비율·차감액만 허용하며, 근거 없는 보상·지급 확약은 계속 차단합니다.
- **사용자 제시 금액 옵트인 (`allow_user_stated_currency: true`):** 주문 조회 도구가 없는 문서 전용 봇을 위한 옵션입니다. `user_messages`에 고객이 제시한 금액과 고객+신뢰 금액의 1단계 산술(예: 검증된 배송비를 차감한 환불액 계산)을 인용할 수 있지만, **근거 없는 보상·쿠폰·지급 확약은 계속 차단**합니다(`is_affirmative_payout_commitment`가 지급 약속 문맥의 파생·사용자 제시 금액을 `ungrounded_currency`로 거부).

## 우회 방지 정규화와 논스 봉투

- **우회 방지 정규화 (`crates/bot-guard/src/normalize.rs`):** 제로폭·BOM·양방향 제어문자(`U+00AD`, `U+200B..=U+200F`, `U+202A..=U+202E`, `U+2060..=U+2069`, `U+FEFF`)를 제거하고 Unicode NFKC와 키릴/그리스 유사문자 ASCII 폴딩을 적용해 원문·소문자·공백 축약 뷰를 스캔하며, 정상적인 사용자 문구는 변형하지 않습니다.
- **논스 봉투 (`crates/bot-guard/src/envelope.rs`):** 내부 추론(`<{ns}-internal-{nonce}>`)과 고객 응답(`<{ns}-customer-{nonce}>`)을 분리하는 라이브러리 프리미티브(`EnvelopeSpec`, `parse_envelope`)로, 중복·겹침 태그, 고객 본문 안의 만료/외부 네임스페이스 태그, 빈 고객 출력을 거부합니다.

## 최소 예제

```yaml
strip_mild_markdown: true
fallback_message: "정확한 내용을 확인한 뒤 곧 안내해 드리겠습니다."
facts:
  check_currency: true
  allow_user_stated_currency: false
leaks:
  tool_names: [knowledge.search, knowledge.read, tool.search]
structure:
  max_bubbles: 3
  forbid_markdown_tables_fences: true
```

관련 문서: [프로필 명세](profile-spec.md) · [선언적 지식](knowledge.md) · [SDK 임베드](sdk.md) · [아키텍처](architecture.md) · [보안](security.md) · [관리자 및 관측성](admin.md)
