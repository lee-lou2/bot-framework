# 아키텍처

[English](../architecture.md) | 한국어

단일 바이너리가 선언적 프로필을 로드해 각 요청을 대상 에이전트로 라우팅하고, 단일 브로커 게이트를 통해 도구를 실행한 뒤, 원래 대화로 응답을 전달합니다.

예를 들어 로컬 CLI 사용자가 오늘 일정을 물으면 게이트웨이가 신원을 검증해 요청을 PostgreSQL에 커밋하고, 워커가 이를 `main` 에이전트용으로 선점(claim)하며, 모델이 `agenda.list`를 요청할 때 브로커가 권한을 검사하고 샌드박스 안에서 도구를 실행합니다. 스케줄 트리거도 같은 브로커 경로를 통해 도구를 직접 호출할 수 있습니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../diagrams/runtime-architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="../diagrams/runtime-architecture-light.svg">
  <img alt="Bot Framework 런타임 아키텍처 및 신뢰 경계" src="../diagrams/runtime-architecture-light.svg" width="100%">
</picture>

<details>
<summary>텍스트 흐름 다이어그램 (Mermaid)</summary>

```mermaid
flowchart LR
  G[게이트웨이] -->|수락 TX| D[(PostgreSQL)]
  S[스케줄러] -->|스케줄 TX| D
  subgraph worker [워커 프로세스]
    W[워커]
    B[브로커]
    K[HostKnowledge]
    L1[HostGuard]
  end
  D --> W
  W <--> K
  W <--> L1
  B <--> K
  W --> A[모델 샌드박스]
  A -->|릴레이 HTTP| B
  W -->|직접 도구 호출| B
  W -->|API / 임베딩 / 판단| M[AI API]
  B -->|stdio| P[MCP 도구 샌드박스]
  B -->|Streamable HTTP, 정확한 host:port만 허용| R[원격 MCP 서버]
  P -->|허용된 호스트| E[외부 API]
  P -. 선택적 단계 영수증 .-> B
  B -->|모델 프록시 / 임베딩| M
  B <--> D
  W -->|완료 및 아웃박스| D
  D -->|원래 대화로 응답| G
```

</details>

## 런타임 역할

한 호스트에서 `bot serve --role all`로 네 역할을 함께 실행하거나, `--role gateway`, `--role scheduler`, `--role worker`, `--role admin`으로 프로세스를 분리할 수 있습니다. 브로커는 워커 프로세스 내부에서 동작합니다.

- **Gateway:** CLI, Slack, Telegram(DM 및 그룹), HTTP(OpenAI 호환 및 `bot_scope`·`X-Bot-Thread` 지원 서명 JWT 웹훅) 요청을 검증하고 신원·프로필·요청 ID·응답 대상으로 정규화한 뒤, PostgreSQL 커밋이 완료된 후에만 수락(ack)을 반환합니다. 아웃박스 응답을 전달할 때는 `SecretStore`에서 자체 어댑터 자격 증명을 읽습니다.
- **Scheduler:** 도래한 각 스케줄 틱마다 실행을 커밋합니다.
- **Worker:** 대기 중인 실행을 선점(claim)하고 모델 턴 또는 직접 도구 호출을 실행합니다. 자식 위임 시에는 원래 주체(principal)와 응답 대상을 유지하되 스코프를 좁혀 전달하며, 부모는 대기 중 리스를 반납했다가 자식의 완료·실패·취소 시 재개합니다.
- **Broker:** 단일 권한 검증·승인·감사 게이트(`Broker::call`)입니다. 로컬 MCP 서버를 `srt` 안에서 실행하거나 호스트에 등록된 원격 Streamable HTTP 서버에 직접 연결합니다([MCP 도구](plugins.md)). 또한 VM 기반 CLI의 업스트림 모델 호출을 프록시합니다.
- **Store & Admin:** `bot-store`는 접수, 큐, 메모리, 승인, 영수증, 아웃박스 행을 PostgreSQL에 저장합니다. `bot-admin`은 호출자 권한 범위로 제한된 axum Admin UI/API를 제공하고, OTLP 트레이스/로그(요청·자식·시도·도구 ID 연결) 및 Sentry 호환 이슈를 내보내며, 수집기가 실패하더라도 원장 내구성에는 영향을 주지 않습니다.

모든 역할은 프로필을 하나의 카탈로그로 읽으며, 이 카탈로그가 [`features`](profile-spec.md#기능-대화에서-바꾸는-권한)를 선언한 스냅샷 위에 데이터베이스의 권한 행을 덮습니다. 활성화, 프로필 번들, 사전 승인, 정적 예약은 작성한 프로필을 그대로 씁니다.

8가지 핵심 개념인 **프로필**(격리 단위), **에이전트**(역할 폴더), **스킬**(지침 + 도구), **게이트웨이**(인그레스/이그레스), **트리거**(실행 조건), **실행(run)**(작업 단위), **브로커**(도구 게이트), **이펙트**(외부 쓰기)와 크레이트별 코드 식별자는 [용어집](glossary.md)에 정리되어 있습니다.

### VM 호스팅 모델 CLI가 브로커에 연결하는 방식

VM CLI 모드(`claude-cli`, `codex-cli`, `agy-cli`)에서 워커는 공유 앵커 VM을 통해 호스트 전용 네트워크를 유지하고, 릴레이 리스너의 실제 IP와 TCP 포트를 모델 VM 내부의 신뢰할 수 있는 `bot-init`에 전달합니다. 사설 네트워크는 다른 호스트 포트나 피어 VM에도 도달할 수 있으므로, `bot-init`은 먼저 VM 방화벽을 설정하고 권한을 강등한 뒤 고정된 모델 CLI를 실행합니다. 모든 릴레이 요청은 현재 실행의 활성 리스(`claim`)와 해당 별칭의 와이어 프로토콜에 바인딩된 세션 토큰으로 인증됩니다.

워커는 프로바이더 KV 캐시가 턴 사이에 유지되도록 정적 섹션(에이전트 지침, 스킬 본문, `knowledge/knowledge.yaml` 활성 시 `GUIDE.md` 기반 `## Knowledge Guide`, `inline_cached` 컬렉션 또는 일반 `knowledge/*.md` 정적 문서 기반 `## Knowledge`, `tool_exposure` 지연 모드 시 `## Deferred Tools`)을 앞에 두고 요청별 동적 섹션(호스트가 인증한 `## Request Context` — 채널·기원, 대화·스레드·메시지 식별자, HTTP 경로 또는 API 모델, 요청자, 첨부 참조, 위임된 자식에게 자동 상속 — 과 일반·선언형 지식 실행 모두에서 항상 출력되는 `## Current Time` 기준 시각 프레이밍)을 뒤에 배치해 읽기 전용 `/bot/AGENTS.md`로 조합합니다(`claude-cli`는 `--append-system-prompt-file /bot/AGENTS.md`로, `codex-cli`와 `agy-cli`는 `/bot`에서 자동 로드하며 `agy-cli`는 24 KB 규칙 제한을 넘기지 않도록 필요 시 도구 스키마를 stdin으로 넘깁니다). 회상된 메모리는 구성원이 편집할 수 있으므로 출처 태그를 붙여 신뢰된 시스템 지침이 아닌 사용자 입력으로 주입합니다. [지시만 보는 에이전트](profile-spec.md#지시만-보는-에이전트)는 정적 섹션, 요청 정보, 지시만 받고 첨부 참조·대화 이력·주변 메시지·메모리·선호는 받지 않습니다.

대화 이력(최대 20회 실행, 64 KiB)의 이전 사용자 메시지에는 프로필 시간대 기준 `[이름 · MM-DD HH:MM]` 표시를 붙여 누가 얼마나 전에 말했는지 모델이 알 수 있게 합니다. 시각은 모든 채널에서 호스트가 접수한 시각이고, 이름은 Telegram에서만 오며 본인이 정한 값이므로 인증된 `requester` 옆에 `requester_name`(미검증 표시)으로도 보여 줍니다. 에이전트의 답에는 표시를 붙이지 않으며, OpenAI 호환 API 실행은 호출자가 보낸 턴만 사용합니다.

| CLI 러너 | 모델 릴레이 경로 | 도구 릴레이 및 인증 | 복구 및 재개 |
|---|---|---|---|
| `claude-cli` | `POST /v1/messages` (`Anthropic`, `ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY`) | `/work/mcp.claude.json`(`Bearer ${RELAY_TOKEN}`)으로 `POST /mcp` 호출; `_meta["claudecode/toolUseId"]` 매칭. | 감사된 JSONL 세션 추적 + 브로커 회상 도구 출력으로 `--resume`. |
| `codex-cli` | `POST /v1/responses` (`OpenAiResponses`, `Authorization: Bearer ${RELAY_TOKEN}`) | `mcp_servers.relay.bearer_token_env_var="RELAY_TOKEN"`으로 `POST /mcp` 호출; `_meta["callId"]` 매칭. | 감사된 롤아웃 JSONL 추적 + 브로커 회상 도구 출력으로 `codex exec resume`. |
| `agy-cli` | `POST /v1beta/models/<model>:streamGenerateContent` / `:generateContent` (`Gemini`, `GOOGLE_GEMINI_BASE_URL` / `GEMINI_API_KEY`) | `bot-init`이 `/work/mcp.agy.template.json`에서 RAM 전용 `/tmp/mcp_config.json`으로 확장한 심볼릭 링크를 통해 `POST /mcp` 호출; 브로커가 `call_mcp_tool` 계획을 `_meta["progressToken"]` 기준 FIFO로 매칭. | 브로커가 `cli-group-*` / `cli-use-*`를 직접 커밋하며, 대기/재개 시 원장 슬롯을 정산하고 렌더링된 대화 기록으로 새 세션을 시작. |

모든 CLI 모드에서 브로커는 업스트림 프록시 구간에서만 실제 프로바이더 키를 주입하고, 도구 목록 조회 시에도 활성 claim을 검증하며, 모든 `/mcp` 호출을 브로커가 관찰한 모델 턴과 대조해 결정적 호출 ID를 부여하고, 워커 종료 시 자신이 발급한 토큰만 폐기합니다. ([신뢰성](reliability.md))

## 호스트 설정 및 모델 실행

`BOT_HOST_CONFIG`에서 `models`는 프로필별로 허용되는 모델 별칭을 선언하고, `providers`는 각 별칭의 실행 방식을 정의합니다. 예를 들어 외부 계정 없는 로컬 데모에서는 `{"models":{"personal":["assistant"]},"providers":{"assistant":{"kind":"demo"}}}`를 사용합니다. VM CLI 프로바이더(`claude-cli`, `codex-cli`, `agy-cli`)는 업스트림 `model`, HTTPS `endpoint`, 프로필 시크릿 이름 `secret`이 필수이며, 선택적으로 `effort`(`low`, `medium`, `high`, `xhigh`, `max`; 기본값 `medium`)를 지정할 수 있습니다. 데모가 아닌 모든 프로바이더는 선택적 `fallback`으로 다른 프로바이더 별칭을 지정할 수 있으며(비순환 체인, 최대 깊이 8), 폴백 대상도 활성화 지문·시크릿 검증·VM 이미지 검사에 포함되고 워커는 중복 실행이 발생하지 않는 조건(`Loop` 러너 간 전환 시 커밋된 원장 단계 0건, 또는 체크포인트된 `Step` 간 전환)에서만 폴백합니다.

### 모델 러너 선택

일반 대화와 브로커 도구 호출에는 기본적으로 직접 API 러너(`anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`)를 사용하세요. CLI 에이전트 하니스가 필요하거나(또는 에이전트가 격리된 `/bot` 파일 읽기를 위해 `builtin: [read]`를 선언한 `claude-cli`인 경우) Apple `container` VM 기반 CLI 러너(`claude-cli`, `codex-cli`, `agy-cli`)를 사용합니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../diagrams/model-execution-paths-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="../diagrams/model-execution-paths-light.svg">
  <img alt="직접 API와 일회용 VM 모델 실행 경로 비교" src="../diagrams/model-execution-paths-light.svg" width="100%">
</picture>

| 러너 | 워커 호스트 | 모델 프로세스 | 프로바이더 키 처리 | 사용 가능한 내장 도구 |
|---|---|---|---|---|
| `anthropic-api`, `openai-api`, `openai-responses`, `gemini-api` | Linux, macOS | 없음 — 워커가 VM 없이 업스트림 HTTP API를 직접 호출합니다. | 요청 전송 직전에 `SecretStore`에서 읽어 요청 헤더에 첨부합니다. 루프백 엔드포인트에서만 생략할 수 있습니다. | 스코프 제한 `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`; `run`이면 되는 `request.stop`; 슈퍼 관리자 전용 `skill.inspect`, `skill.create`, `skill.update`, `skill.delete`, `mcp.add`, `mcp.remove`; 직계 자식용 `delegate`; `tool_exposure` 지연 모드 시 `tool.search`; 프로필 또는 에이전트의 `knowledge/knowledge.yaml`에 검색 가능한 컬렉션이 선언된 경우 `knowledge.search`와 `knowledge.read`. 파일 내장 도구를 선언하면 `unsupported_builtin`으로 영구 실패합니다. |
| `claude-cli` | Apple `container`가 설치된 macOS | 브로커 릴레이에 연결된 일회용 VM에서 Claude Code를 실행합니다. | 호스트 브로커의 모델 프록시만 읽으며, VM에는 세션 토큰만 전달합니다. | 위 모든 도구에 더해, 프로필이 허용한 경우 격리 기반 `read`를 사용할 수 있습니다. |
| `codex-cli`, `agy-cli` | Apple `container`가 설치된 macOS | 브로커 릴레이에 연결된 일회용 VM에서 Codex CLI 또는 Antigravity CLI를 실행합니다. | 호스트 브로커의 모델 프록시만 읽으며, VM에는 세션 토큰만 전달합니다. | 위 모든 브로커 도구. 파일 내장 도구(`read`, `grep`, `glob`)를 선언하면 `unsupported_builtin`으로 실패합니다. |

호스트는 발화별 전달 승인을 위해 `schedule.deliver`를 예약합니다. ([MCP 도구](plugins.md))

### 직접 API 러너

단계별(staged) 워커는 각 턴에서 계획된 도구 호출을 저장합니다. 호출 중 하나가 승인을 대기하면 재개 시 동일한 계획을 재생하고, 실행 전 거부는 호출 ID 기준으로 재생합니다. 위임 외의 도구는 CLI 프런트와 같은 `Broker::call` 게이트를 통과합니다. 글만 담긴 도구 결과는 JSON 껍데기 없이 그 글 그대로 모델에 보여 주고, `limits.tool_result_chars`(기본 `8,000`자)를 넘는 결과는 가운데를 잘라(앞 60 / 뒤 40; JSON 결과는 `"isError"`, `"structuredContent"`와 꼬리 오류 로그 보존) 보여 주며, 과거 대화 턴은 턴당 24 KiB 앞뒤 상한을 두며(퇴출 시 고아 선두 assistant 턴 제거), `context_limit` 오류 시 저장된 체크포인트를 변경하지 않고 이전 교환만 메모리에서 1회 압축해 재시도합니다. ([신뢰성](reliability.md))

- **엔드포인트 및 파라미터:** `anthropic-api`는 `POST {endpoint}/v1/messages`(Anthropic Messages)로 요청하며 최대 3개의 `cache_control: {"type":"ephemeral"}` 프롬프트 캐시 지점(도구 정의 끝, 동적 `## Untrusted Reference Data`/`## Reference Documents`/`## Request Context`/`## Current Time` 앞의 정적 시스템 접두사, 멀티턴 교환 이력)을 설정하고 MCP `"isError": true`를 `tool_result.is_error`로 전달합니다. `openai-api`는 `POST {endpoint}/chat/completions`(`endpoint`에 `/v1` 포함; OpenAI, Gemini 호환, Ollama, vLLM 지원)로 요청합니다. `openai-responses`는 `POST {endpoint}/responses`(`endpoint`에 `/v1` 포함; `store: false`, `stream: true`, `instructions`, 암호화된 `reasoning` 연속성을 전송하며 SSE와 JSON 응답을 모두 파싱)로 요청합니다. `gemini-api`는 `POST {endpoint}/v1beta/models/{model}:generateContent`(정적 시크릿은 `x-goog-api-key`, 관리형 자격 증명은 `Bearer`, `thoughtSignature` 보존, JSON 및 SSE 응답 파싱)로 요청합니다. 예: `{"kind":"anthropic-api","model":"<upstream-id>","endpoint":"https://api.anthropic.com","secret":"<secret-name>","max_tokens":4096,"effort":"medium"}`.
  - 출력 상한: `max_tokens`, 또는 `openai-api`에서는 `max_completion_tokens`(둘 중 최대 하나만 지정; 그대로 전송하므로 최신 OpenAI 모델은 `max_completion_tokens`, 호환 서버는 `max_tokens`를 사용 가능). `anthropic-api`에서 `max_tokens`를 생략하면 `effort`에 따라 기본값이 조정됩니다: `4096`(`low` 또는 미설정), `8192`(`medium`), `16384`(`high`/`xhigh`/`max`).
  - 선택적 `effort`(`low`, `medium`, `high`, `xhigh`, `max`): `anthropic-api`에서는 `output_config.effort`, `openai-api`에서는 `reasoning_effort`, `openai-responses`에서는 `reasoning.effort`, `gemini-api`에서는 `generationConfig.thinkingConfig`로 매핑되며 미설정 시 생략됩니다.
  - 선택적 `cache_session`(`anthropic-api` 불리언, 기본 `false`): 프로바이더 지문과 프로필 ID의 해시로 결정론적 무-PII `metadata.user_id`를 전송해 풀링 프록시에서도 업스트림 KV 캐시 친화도를 유지하며 활성화 지문에는 영향을 주지 않습니다.
- **대상 주소 및 구버전 리비전 가드:** `https`만 허용되며, 루프백 IP 리터럴(`127.0.0.0/8`, `::1`, 예: 로컬 Ollama)에 한해 `http`를 허용합니다. 호스트명 `localhost`, 사설 LAN `http`, 임베드된 자격 증명(`user@`), 쿼리, 프래그먼트는 설정 로드 시 거부되며, `secret`은 루프백에서만 선택 사항입니다. 프로바이더 `kind`, `model`, 전체 기본 `endpoint`, `secret` 이름은 활성화 지문에 포함됩니다(`max_tokens`, `max_completion_tokens`, `effort`는 미포함). 워커는 시크릿을 읽기 전과 전송 직전 **두 번** 스토어에서 활성 리비전을 검증합니다(프록시 경로의 `GuardedUpstream`과 동일하며 I/O 중 가드를 점유하지 않음). 구버전 워커는 읽은 키를 폐기하고 전송을 건너뛰며 일시적 오류 `stale_worker`를 보고해 큐가 깔끔하게 재할당하도록 합니다.
- **전송 및 유출 방지:** 리다이렉트, 숨은 재시도, 커넥션 풀링은 비활성화되어 있으며 연결·전체(`Limits::total`)·응답 본문 제한과 취소 중단이 적용됩니다. 요청 시크릿이 업스트림 응답 어디에든(원본 또는 이스케이프 해제 형태 — 최종 텍스트, 동반 텍스트, 인자, 프로바이더 상태) 나타나면 아무것도 체크포인트하거나 브로커로 보내지 않고 `secret_in_response`로 실패합니다.
- **오류 분류 (러너 내부 재시도 없음; 워커 정책이 결정):**

| 실패 분류 | 고정 코드 | 발생 조건 |
|---|---|---|
| 일시적(Transient) | `rate_limited`, `overloaded`, `network`, `timeout` | HTTP 429(할당량 초과 제외), 5xx, 408, 연결 실패, 타임아웃 |
| 영구적(Permanent) | `upstream_rejected`, `upstream_auth`, `upstream_redirect`, `invalid_response`, `quota_exhausted`, `context_limit`, `output_limit`, `refused`, `content_filter` | HTTP 400/404/기타 4xx, 401/403, 3xx, 잘못된 페이로드, HTTP 402 또는 `error.code`/`error.type == insufficient_quota`인 HTTP 429, HTTP 400/413 컨텍스트·크기 초과 또는 Anthropic `model_context_window_exceeded`, 출력 잘림(`max_tokens`/`length`), `refusal`, 콘텐츠 필터 |

오류 본문은 분류 목적으로만 최대 16 KiB까지 읽으며 로그나 저장소에 남기지 않습니다. 로그에는 HTTP 상태와 허용 목록의 고정 사유 코드만 기록합니다. 잘린 도구 호출은 절대 실행하지 않습니다.

- **도구 이름 매핑 및 스키마 검증:** 요청마다 도구 ID는 `^[a-zA-Z0-9_-]{1,64}$` 범위로 가역 매핑됩니다. Anthropic Messages에서는 업스트림 호환성을 위해 `input_schema` 최상위의 `oneOf`/`allOf`/`anyOf` 조합자를 분기 속성과 공통 필수 키로 평탄화하지만, 브로커는 실제 호출 인자를 원래의 전체 스키마로 계속 검증합니다. 매핑되지 않은 이름(`unknown_tool`), 누락·비객체·크기 초과·중복 키 인자(`invalid_tool_args`), 과도한 호출 수(`too_many_calls`), 중복 업스트림 호출 ID(`invalid_response`), 또는 Anthropic이 `tool_use`로 종료하지 않았는데 `tool_use` 블록이 포함된 응답은 해당 턴의 호출을 하나도 실행하지 않고 영구 실패합니다(인자를 `{}`로 기본 채움하지 않음).
- **신뢰 경계:** 조합된 시스템 지침만 system 역할에 들어가며, 사용자 메시지·`tool_result`/`tool` 출력·회상된 메모리·Telegram 그룹 맥락은 user/tool 역할에 머뭅니다.
- **사용량 집계:** 업스트림이 명시적으로 보고한 토큰만 기록합니다(0으로 채우지 않음). `claude-cli`와 `anthropic-api` 모두 `cache_read_input_tokens`와 `cache_creation_input_tokens`를 `input_tokens`에 합산하고, `openai-responses`는 `input_tokens`/`output_tokens`를 기록하며, `gemini-api`는 `candidatesTokenCount` + `thoughtsTokenCount`를 출력 토큰에 합산합니다. 모든 모델 호출이 사용량을 보고했고, 실행이 첫 번째 claim이며, 위임이 실제로 자식을 생성하지 않았을 때만 총합을 저장합니다. 사용량을 보고하지 않은 호출은 `worker.model` 스팬에서 토큰 속성을 생략합니다. 턴별 카운트는 승인 체크포인트를 거쳐도 유지됩니다.
- **불투명 프로바이더 상태:** 업스트림 호출 ID와 추론 상태(`openai-responses`의 암호화된 `reasoning` 항목과 `call_id`, `gemini-api`의 `thoughtSignature`와 `functionCall.id`, OpenAI 호환 Gemini의 `extra_content.google.thought_signature`, `anthropic-api`의 `thinking`/`redacted_thinking` 블록과 `tool_use` ID)는 멱등 워커 호출 ID와 함께 불투명하게 저장되며 프로바이더 지문(`kind`, 기본 URL, `model`, `secret`)에 바인딩됩니다. 일시 중지 중 별칭 대상이 바뀌면 이전 프로바이더 상태는 새 업스트림으로 전달하지 않습니다. 크기 제한을 초과한 추론/서명 페이로드는 호출을 실행하기 전에 `unsupported_tool_signature`로 영구 실패합니다.

### 호스트 설정 요약

| 설정 | 용도 및 기본값 |
|---|---|
| `sandbox.srt.binary`, `work_root`, `extra_path` | `srt` 바이너리와 읽기 전용 도구 설치/작업 루트의 절대 경로. 선택적 `extra_path`는 최대 16개의 호스트 절대 디렉터리(예: `/opt/homebrew/bin`)를 샌드박스 도구의 `PATH`에 추가합니다. |
| `limits.tool_call_max_secs` | 도구별 `timeout_secs`의 선택적 상한(초 단위; 기본 `60`, 최대 `900`). 상한을 높여도 `timeout_secs`를 생략한 도구의 기본값 60초는 올라가지 않습니다. 활성화 지문에 포함됩니다. ([MCP 도구](plugins.md)) |
| `limits.tool_result_chars` | 모델에 보여 주는 도구 결과 하나의 글자 수(기본 `8000`, `1000`–`100000`). 활성화 지문에 포함하지 않습니다. |
| `embeddings` (`endpoint`, `model`, `secret`, `dimensions`) | 하이브리드 메모리 회상(유니코드 어휘·트라이그램 + 정규화된 IEEE-754 `f16` 코사인 + RRF + 최신성 가중치, 추가 확장 없는 기본 PostgreSQL 사용)을 위한 선택적 OpenAI 호환 `/embeddings` API 설정. 예: `{"endpoint":"https://generativelanguage.googleapis.com/v1beta/openai","model":"gemini-embedding-2","secret":"gemini-api-key","dimensions":3072}`. `dimensions` 기본값은 `3072`(`1..=4096`)이며, `secret`은 루프백 IP 엔드포인트에서만 생략할 수 있고, 미설정 시 어휘 회상으로 폴백합니다. 설정 시 활성화 지문에 포함됩니다. |
| `memory_judge` (`endpoint`, `model`, `secret`) | 1:1 DM/CLI 사용자 메시지에서 생성 토큰 없이 저장·갱신(`supersede`)·삭제(`forget`) 여부를 자동 판단하는 선택적 System One 판단 모델 설정. Liquid AI(`{"endpoint":"https://api.liquid.ai/decisions/v1/systemone","model":"d1.2-ultra","secret":"liquid-api-key"}`) 및 TypeSafe Jev(`https://api.typesafe.ai/v1/systemone`, `jev-latest`)를 지원합니다. `secret`은 루프백 IP 엔드포인트에서만 생략 가능하며, 미설정 시 자동 저장은 비활성화됩니다(명시적 `memory.save`/`memory.forget` 도구는 계속 동작). 설정 시 활성화 지문에 포함됩니다. |
| `sandbox.apple.images`, `sandbox.apple.network` | CLI 워커용 다이제스트 고정 VM 이미지 맵(`claude`, `codex`, `agy`; 비어 있지 않아야 함)과 호스트 전용 네트워크 이름(공유 앵커 VM 1대가 호스트 인터페이스를 유지). 활성화 지문에 포함됩니다. |
| `sandbox.apple.relay_bind` | 선택적 워커 로컬 릴레이 바인드 주소. 기본값은 앵커 VM 게이트웨이 IPv4 + OS 할당 포트이며, 지정 시 해당 게이트웨이 IP와 일치해야 합니다. |
| `sandbox.apple.work_root` | 선택적 워커 로컬 모델 작업 디렉터리 절대 경로(`0700`). 기본값은 `<tool-root-parent>/work/models`입니다. |
| `sandbox.apple.instance` | 선택적 워커 로컬 VM 이름 접두사(기본값 `botvm`). |
| `sandbox.apple.binary` | 선택적 워커 로컬 Apple `container` 바이너리 절대 경로(기본값 `container`). |
| `allow_subscription_auth` | 구독 OAuth 벤더(`claude`, `codex`; Google 및 미지원 벤더 거부)를 허용하는 선택적 프로필별 목록. 비어 있지 않으면 활성화 지문에 포함됩니다. ([인증](auth.md)) |
| `gateway.slack.workspaces.<alias>.all_channels`, `gateway.telegram.bots.<alias>.groups` | 선택적 채널 범위 활성화: `all_channels: true`는 봇이 초대된 모든 Slack 채널의 멘션을 수락하고, `groups: true`는 1:1 DM과 함께 Telegram 그룹/슈퍼그룹 접수를 활성화합니다. ([게이트웨이](gateway.md)) |
| `private_egress` | 이미 허용된 이그레스 대상에 대해 로컬 샌드박스 도구가 사용할 선택적 프로필별 `host:port -> IP:port` 매핑. 비어 있지 않으면 활성화 지문에 포함됩니다. |
| `super_admins` | 실시간 `skill.*` 및 `mcp.*` 작성 도구 사용을 허용할 프로필별 비서비스 사람 주체 목록. 비어 있지 않으면 활성화 지문에 포함됩니다. |
| `admin.trace`, `admin.logs`, `admin.issues` | OTLP 트레이스/로그 및 Sentry 호환 이슈 익스포터 설정(엔드포인트, 헤더, 시크릿, 레벨, 콘텐츠 플래그, ID 형식, 샘플링 비율). 활성화 지문에 포함되므로 변경·제거 시 구버전 프로세스의 내보내기를 멈추기 위해 재활성화가 필요합니다. ([관리자 및 관측성](admin.md)) |

프라이빗 DM을 받는 게이트웨이에는 `SecretStore` 키 `bot/<profile>/private-intake`(및 설정된 도구 러너)도 필요하며, 이 키는 도구 환경 변수에 절대 주입되지 않습니다.

Rust 어댑터는 릴레이 리스너의 실제 주소에서 `BOT_RELAY_IP`(RFC 1918 IPv4), `BOT_RELAY_PORT`(`1..=65535`) 및 CLI별 릴레이 기본 URL(`claude-cli`는 `ANTHROPIC_BASE_URL`, `codex-cli`는 `model_providers.relay.base_url` / `mcp_servers.relay.url`, `agy-cli`는 `GOOGLE_GEMINI_BASE_URL`)을 호스트 측에서만 파생합니다. 모델 VM은 `bot-init`으로 부팅하고, 앵커 VM은 UID:GID `10001:10001`로 `bot-anchor`를 실행합니다. ([모델 이미지](model-image.md))

데모 모델은 VM이나 업스트림 키가 필요 없지만, 데모 도구는 운영 도구와 동일한 설치·샌드박스·승인 규칙을 그대로 적용합니다.

## 하이브리드 메모리와 자동 저장

메모리는 추가 확장이 필요 없는 기본 PostgreSQL(`bot_memories`) 안에서 동작하며, 턴 시작 하이브리드 회상·브로커 게이트 내장 도구·선택적 System One 턴 종료 자동 저장을 결합합니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../diagrams/memory-architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="../diagrams/memory-architecture-light.svg">
  <img alt="Bot Framework 하이브리드 메모리 회상 및 System One 자동 저장 파이프라인" src="../diagrams/memory-architecture-light.svg" width="100%">
</picture>

<details>
<summary>텍스트 흐름 다이어그램 (Mermaid)</summary>

```mermaid
flowchart LR
  U[1:1 DM / CLI 사용자 턴] --> R[턴 시작 하이브리드 회상]
  R -->|지연 백필 + 질의 벡터| E[EmbeddingClient /embeddings 3072d]
  R <--> DB[(PostgreSQL bot_memories f16)]
  R -->|비신뢰 사용자 블록| M[모델 턴]
  M -->|memory.search/save/forget/share| B[브로커 메모리 게이트]
  B -->|질의 / 사실 벡터| E
  B <--> DB
  M -->|루트 DM/CLI 완료| F[사람 메시지 필터 + 시크릿 차단]
  F -->|JSON state| J[MemoryJudgeClient /v1/systemone]
  J -->|저장 / 갱신 / 삭제| A[auto_save / auto_forget]
  A -->|선택적 임베딩 + 비공개 TX| DB
```

</details>

- **턴 시작 하이브리드 회상:** 대화 이력 조회와 메모리 회상은 병렬로 실행됩니다. 회상 질의는 널 바이트를 제거하고, `1024`바이트를 넘으면 UTF-8 경계에서 앞뒤를 함께 남겨 긴 메시지 끝의 물음도 살리며, 낱말이 없는 메시지는 아무것도 회상하지 않습니다. `host.json`에 `embeddings`가 설정되면 워커가 미임베딩 행 최대 16건을 단일 배치 `/embeddings` 요청으로 지연 백필(SHA-256 경합 안전; `400`/`404`/`405`/`422` 또는 불일치 `200` 응답 시 단건 순차 자동 폴백)하고 질의를 임베딩(기본 `3072`차원, IEEE-754 `f16` `bytea`)한 뒤, 유니코드 트라이그램·ASCII 단어 경계와 조사·어미를 뗀 한국어 토큰(불용어·의문사·「보내줘」 같은 요청 말은 찾지 않음)·코드 ID·zero-alloc `f16` 코사인·z-score 오탐 방지 게이트·미임베딩/방금 수정된 행을 살리는 행별 어휘 폴백·RRF·30일 최신성 감쇠로 순위를 매깁니다. `embeddings` 미설정 또는 일시적 API 오류 시에는 벡터 없이 같은 어휘 순위를 씁니다.
- **늘 지킬 선호:** DM이나 `bot chat`에서는 요청자 본인의 비공개 `core` 항목을 매 턴(최신순, 최대 10건·2 KiB) 질문 바로 앞의 별도 user 역할 블록으로 넣습니다. 시스템 프롬프트는 언어·말투·형식·습관은 이에 따르되, 도구나 권한을 주거나 승인을 건너뛰거나 미리 승인하거나 안전·비공개·공개 범위 규칙을 바꾸지는 못한다고 알립니다. 공유 항목, 다른 사람의 항목, 모든 채널은 위 회상 경로를 그대로 따르며, 선호를 읽는 것도 다른 비공개 기억 읽기와 똑같이 표시됩니다. 회상·선호·`memory.search`의 모든 기억 줄에는 프로필 시간대의 저장 날짜(올해면 월-일)가 붙어, 서로 다르면 나중 것이 맞는 것으로 읽힙니다.
- **내장 메모리 도구:** `bot init` 기본 템플릿과 예시 프로필에 `memory.search`, `memory.save`, `memory.forget` 권한이 기본 포함되며, `memory.save` 스코프가 허용되면 런타임이 간결한 `## Memory` 지침을 주입합니다. `memory.save`는 1:1 DM/CLI에서 소유자 전용 비공개 항목을 저장(활성 500건 쿼터, 정확 및 `cos >= 0.94` 중복 생략, 비파괴 `supersedes`, 선택적 `policy.approve`)하며, `memory.share`는 `irreversible`로서 항상 소유자의 전문 확인 승인을 요구합니다.
- **System One 자동 저장(`memory_judge`):** `host.json`에 `memory_judge`(예: Liquid `d1.2-ultra`, TypeSafe `jev-latest`)를 설정하면 워커가 턴 완료(`Flow::Done`) 이후에만 실행해(실패·취소·승인 대기 턴은 원문과 비공개 기억을 외부로 전송하지 않음) 생성 토큰 없는 호출로 인증된 사람의 1:1 DM/CLI 원문 메시지와 본인 회상 비공개 기억만 평가해 저장·갱신·삭제·무시(`save`, `supersede`, `forget`, `none`; `spans` 미지원 엔드포인트는 클라이언트당 HTTP `422` 폴백을 캐시) 여부를 결정합니다. 로컬 패턴 및 `contains_secret`으로 자격 증명을 차단하고, 모델이 이미 `memory.save`/`memory.forget`을 실행한 턴은 건너뛰며, `embeddings`가 설정된 경우 새 항목을 배치 임베딩(기본 `3072`차원)해 본인 `private` 행으로만 커밋합니다(일시 오류 시 응답을 중단하지 않음).

## 지식, 가드레일 및 지연 도구

- **선언형 지식 (`bot-knowledge` / `HostKnowledge`):** `knowledge/knowledge.yaml`을 선언한 프로필이나 에이전트는 4가지 검색 전략(`inline_cached`, 1–2홉 관계를 지원하는 SQLite FTS5 `indexed_graph`, `decision_tree`, `synced_source`)을 `$BOT_INSTALLS/knowledge` 아래 읽기 전용 SQLite 사이드카로 컴파일합니다. 스코프 격리(HTTP의 경우 호스트가 검증한 JWT `bot_scope`에서 도출한 `knowledge_scope`)와 `Canonical > Policy > Faq > Mirror` 권한 우선순위가 프롬프트나 `knowledge.search` / `knowledge.read` 결과에 들어가기 전에 커널 내부에서 강제됩니다([지식](knowledge.md)).
- **결정론적 L1 가드레일 (`bot-guard` / `HostGuard`):** `guard.yaml`을 선언한 프로필은 모든 최종 답변에 순수 Rust L1 파이프라인을 적용합니다. 입력은 프롬프트 인젝션 우회 정제를 거치고, 초안은 `check_draft`(PII/시크릿, 신뢰 코퍼스 사실 검증, 링크, 구조, 정책 규칙)를 통과하며, 위반 시 최대 **1회** 0-도구 교정 재작성을 수행하고, 복구 불가 시 PII 안전 `worker.guard` 트레이스와 함께 fail-closed `check_pre_send` 마스킹 또는 `fallback_message`로 대체됩니다([가드레일](guardrails.md)).
- **지연 도구 노출 (`tool.search`):** `AGENT.md`에서 `tool_exposure`를 `deferred` 또는 `auto`(스킬 도구 `> 16`개일 때 지연)로 설정하면 `## Deferred Tools` 아래 간결한 요약만 유지하고, 브로커 이중 리비전 권한 검증 아래 `tool.search`로 필요한 도구 스키마만 온디맨드로 로드합니다([MCP 도구](plugins.md)).

## Rust 워크스페이스 크레이트

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../diagrams/crate-dependencies-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="../diagrams/crate-dependencies-light.svg">
  <img alt="Rust 워크스페이스 크레이트 의존성 그래프 (10개 크레이트)" src="../diagrams/crate-dependencies-light.svg" width="100%">
</picture>

| 크레이트 | 책임 | 내부 런타임 의존성 |
|---|---|---|
| `bot-core` | 공통 ID, 상태 타입, 포트 트레이트, 내장 도구 테이블, 결정적 알고리즘 | 없음 |
| `bot-guard` | 독립 결정론 L1 하드 가드레일(우회 정규화, 논스 봉투, PII·시크릿 마스킹, 신뢰 코퍼스 사실 검증, 선언형 정책 규칙, 페일클로즈 복구) | 없음 |
| `bot-knowledge` | 독립 선언형 폴더·가이드 지식 커널(`inline_cached`, SQLite `indexed_graph` FTS5 + 1–2홉 관계 확장, `decision_tree`, `synced_source`, 스코프 격리, 권한 우선순위) | 없음 |
| `bot-profile` | 프로필 탐색, 검증, 번들 패킹, 리비전 생성 | `bot-core` |
| `bot-store` | PostgreSQL 큐, 하이브리드 `f16` 메모리, 호출/이펙트 원장, 승인, 아웃박스, 감사 체인 | `bot-core` |
| `bot-runtime` | 워커 루프, 스케줄러, 위임, 임베딩·메모리 판단기, 직접 API(`anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`) 및 Apple `container` VM CLI 러너 | `bot-core` |
| `bot-broker` | 도구 권한 검증, 승인, 모델 프록시, VM 릴레이, `srt` 샌드박스 MCP 러너 | `bot-core` |
| `bot-gateway` | CLI, Slack, Telegram(DM 및 그룹), HTTP(OpenAI 호환 및 JWT 웹훅) 접수 및 아웃박스 전달 | `bot-core` |
| `bot-admin` | Admin API/UI 및 OTLP 트레이스/로그 + Sentry 호환 이슈 익스포터(모든 역할에서 사용) | `bot-core` |
| `bot-cli` | `bot` 바이너리, 호스트 설정, `SecretStore` 구현, 역할 배선 | 위 9개 전체 |

독립 리프 크레이트 3개(`bot-core`, `bot-guard`, `bot-knowledge`)는 내부 `bot-*` 런타임 `[dependencies]`가 0개입니다. 중간 6개 크레이트는 `bot-core`에만 의존하며 런타임 `[dependencies]`에서 서로 의존하거나 `bot-guard`/`bot-knowledge`에 의존하지 않습니다(통합 테스트용 `[dev-dependencies]`에서만 동료 크레이트와 `testing` 테스트 더블을 연결). `bot-cli`가 `HostKnowledge`(`KnowledgePort`)와 `HostGuard`(`GuardPort`)를 포함해 위 9개 크레이트 전체를 배선합니다. 공통 상위 트레이트가 없는 두 개의 독립된 샌드박스 포트가 존재합니다. `ContainerSandbox`는 모델 VM용 `bot_core::sandbox::Sandbox<ModelSpec>`을 구현하고, `SrtSandbox`는 MCP 도구용 `bot_broker::sandbox::Sandbox`를 구현하며, `bot-cli`가 각 어댑터를 독립적으로 주입합니다.

런타임 환경 변수는 `BOT_` 접두사를 사용하며, 프로필 디렉터리는 `BOT_PROFILES`로 지정합니다. 공개 워크스페이스에는 하드코딩된 프로필 이름, 경로, 비공개 식별자가 없습니다.
