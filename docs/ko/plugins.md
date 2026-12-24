# MCP 도구 플러그인과 내장 도구

[English](../plugins.md) | 한국어

운영자는 `host.json`(`BOT_HOST_CONFIG`)에 도구 서버를 등록하고, 프로필은 `tools.yaml`에서 서버 별칭으로만 참조합니다. 서버는 별도 프레임워크 라이브러리 없이 표준 MCP(`initialize`, `tools/list`, `tools/call`)를 구현하는 언어 무관 프로세스입니다. 최소 단계별 가이드는 [first-tool.md](first-tool.md)를, 프로필 스키마 규칙은 [profile-spec.md](profile-spec.md)를 참고하세요.

## 로컬 도구 서버 (MCP stdio)

`host.json`의 `servers` 아래에 로컬 서버를 선언합니다.

```json
{
  "servers": {
    "agenda": {
      "root": "/opt/bot/servers/agenda",
      "command": ["bin/server", "--stdio"]
    }
  }
}
```

- `root`는 코드만 담긴 절대 경로 디렉터리이며, `command[0]`은 `root` 내부의 실행 가능한 일반 파일 상대 경로입니다. 나머지 인자는 셸 확장 없이 그대로 전달됩니다. 심볼릭 링크와 특수 파일은 거부됩니다. 비밀과 런타임 데이터는 `root` 밖에 두세요.
- **콘텐츠 주소 지정 설치:** 기동 시 호스트는 `root`를 읽기 전용 설치 디렉터리로 복사하고 파일 내용, 상대 경로, 실행 비트, 디렉터리, `command`로부터 결정적 SHA-256 리비전을 계산합니다([`crates/bot-core/src/install.rs`](../../crates/bot-core/src/install.rs)). 승인 카드와 브로커 실행이 이 리비전을 고정하므로 코드가 바뀌면 이전 카드는 무효화됩니다. 로컬 stdio 서버는 항상 호출마다 새 임시 작업 디렉터리에서 실행됩니다. 역할 분리 배포에서는 결정 호스트와 실행 호스트에 동일한 패키지를 배포해야 합니다.
- **프라이빗 egress(`private_egress`):** 사설망 서비스를 호출하는 로컬 도구를 위해 운영자는 `host.json`에 프로필별 목적지를 고정할 수 있습니다(예: `{"private_egress":{"personal":{"calendar.internal:443":"10.0.0.8:443"}}}`). 도구 `egress` ∩ 프로필 상한 검증 후 샌드박스 프록시는 고정된 IP와 포트로만 연결합니다.

## 원격 도구 서버 (Streamable HTTP)

로컬 파일을 설치하지 않고 이미 실행 중인 MCP 서버에 Streamable HTTP로 연결합니다.

```json
{
  "servers": {
    "docs": {
      "transport": "http",
      "url": "https://mcp.example/api",
      "auth": {"kind": "bearer", "secret": "docs-token"}
    }
  }
}
```

- **URL 및 HTTP 규칙:** `https`가 필수이며, `http`는 정규 IPv4 루프백 리터럴(`127.0.0.0/8`)에서만 허용됩니다. IPv6 리터럴(`[::1]` 포함), `user:pass@`, `#` 프래그먼트, 잘못된 포트, 비정규 숫자 IPv4 표기(`0x7f000001`, `2130706433`, `0177.0.0.1`, `127.1`, 끝 마침표)는 거부합니다. 리다이렉트와 숨겨진 재시도 없이 응답 크기와 타임아웃을 제한합니다.
- **인증(`auth`):** 선택 사항이며 정적 `{"kind": "bearer", "secret": "<name>"}`(호출 프로필의 `SecretStore` 조회) 또는 관리형 OAuth `{"kind": "oauth", "credential": "<name>"}`(호스트 암호화 `bot_credentials`에서 조회, `bot auth login --profile <p> --server <alias>`로 PKCE 로그인, `tools/call` 전송 전 `401` + `WWW-Authenticate` 응답 시 1회 강제 갱신 후 재시도 — 전송 후에는 재시도 금지; [auth.md](auth.md) 참고)를 지원합니다. 토큰은 `Authorization` 헤더에만 실리며 로그·감사에 기록되지 않습니다. 서버 응답 어디에서든(원본 본문, 디코딩 텍스트, 키, 숫자 인코딩, `nextCursor`, 세션 ID, 크기 초과 비2xx 오류 본문의 64 KiB 접두사 포함) 자격 증명 값이 감지되면 거부됩니다(탐색/목록 조회는 `response_credential`, 도구 호출은 `result_credential`). 자격 증명이 없으면 호출이 차단됩니다.
- **Egress 및 DNS 고정:** `url`의 정확한 `host:port`가 도구 `egress` ∩ 프로필 상한에 포함되어야 합니다. 매 연결마다 모든 DNS 응답을 검증해 사설·루프백·링크로컬 IP가 *하나라도* 있으면 거부하고(전역 사설망 설정으로 완화 불가) 검증된 공개 IP 간에는 직접 연결 페일오버를 수행합니다. 모든 아웃바운드 단계(`server/discover`, `tools/list`, 레거시 `initialize`, `tools/call`, 세션 종료) 직전에 브로커는 프로세스의 활성 리비전을 재확인하며 오래되었거나 읽을 수 없으면 전송 전에 중단합니다.
- **프로토콜 협상:** MCP `2026-07-28`(읽기 전용 `server/discover`로 탐색, `x-mcp-header` 인자를 `Mcp-Param-*` 헤더로 반복 전송)과 레거시 `2025-11-25`, `2025-06-18`, `2025-03-26`(`initialize` -> `initialized` 및 세션 ID 사용, `2025-06-18`부터 `MCP-Protocol-Version` 전송)을 지원합니다. 버전 탐색이나 재시도에 쓰기 `tools/call`을 절대 사용하지 않습니다.
- **제약 및 실패 의미론:** 원격 도구는 `effects: true`, `secrets`, `env`를 선언할 수 없으며(활성화 시 거부), 아웃바운드 `_meta`에는 `bot/call-id`, `bot/profile-id`, `bot/run-id`만 실립니다(`bot/principal`, `bot/trigger`, `bot/conversation`, `bot/destination` 제외). JSON-RPC 요청 ID가 일치하는 `2xx` 응답만 확정 결과로 인정하며, 연결 끊김·타임아웃·비`2xx` 응답(`401`/`403`/`5xx` 포함)은 실행 결과를 불명확 상태로 남깁니다(쓰기는 보류, 읽기는 일시적 재시도). 설치 리비전은 `url`, `transport`, bearer 비밀 이름을 묶습니다.

### 도구 정의 잠금 (`tools.lock.yaml`)

서버가 kebab-case가 아닌 도구 이름(예: `get_forecast`)을 노출하면 `tools.yaml` 항목에 `name`을 지정합니다(`[A-Za-z0-9_.-]+`, <= 128자, 기본값은 `id`). 모델·스코프·승인은 `skill.id`를 사용하고, MCP `tools/list`, `tools/call`, `Mcp-Name`은 `name`을 사용합니다. 잠금 불일치는 `lock-name-mismatch`로 실패합니다.

`tools.yaml`에서 `input`을 생략하면 로더가 같은 폴더의 `tools.lock.yaml`에서 입력 스키마와 설명을 읽습니다(모델에 보이는 설명 우선순위: 잠금 설명 -> 스키마 `description` -> 도구 ID, 최대 4 KiB UTF-8; 인라인 `input`이 있으면 잠금을 무시; 둘 다 없으면 `missing-input`으로 실패). 배포 전에 동기화된 `description` 텍스트에 프롬프트 주입 지시가 없는지 반드시 검토하세요.

```sh
bot mcp sync <skill-dir-under-BOT_PROFILES>
```

- `bot validate`와 동일한 로더로 디렉터리 구조, 심볼릭 링크 부재, `profile.yaml`(`id == folder`), 대상 `SKILL.md`(프런트매터, 이름 일치, 단일 파일 64 KiB 상한)를 검증하며 해당 프로필의 비밀 저장소에서만 자격 증명을 읽습니다.
- 모든 `tools/list` 페이지를 가져와(최대 16페이지 / 4,096개 도구; 잘못되거나 반복되는 `nextCursor`, 조회 도중 `list_changed` 거부), `tools.yaml`에 선언된 도구만 필터링하고(누락·중복 서버 이름 실패), 수락 전 전체 응답에서 자격 증명 유출을 검사한 뒤, 프로필 어휘 기준으로 입력 스키마를 검증하고 결정적 `{id, name, description, input_schema, sha256}` 항목을 기록합니다. 여기서 `sha256`은 `{"name","description","inputSchema"}`의 RFC 8785 정규 JSON 다이제스트입니다.
- 원격(`transport: "http"`, 정적 bearer 또는 OAuth)과 로컬(`stdio`) 서버를 모두 지원합니다. 로컬 stdio 동기화는 읽기 전용 설치본에서 `srt` 샌드박스 안에 네트워크 이그레스 0, 시크릿 0, 선언된 비시크릿 `env.yaml` 항목만으로 실행한 뒤 프로세스 그룹을 종료·회수합니다. 실행 후 `bot validate`로 전체 프로필 참조와 에이전트당 64 KiB 스킬 합계를 확인하세요.
- 실행 시점에 브로커는 HTTP와 stdio 서버 모두에서 호출 전 서버의 실시간 도구 정의 다이제스트를 잠금 파일과 비교합니다(`tool_definition_changed`, `tool_missing`).

## 도구 선언과 표준 호출 흐름

`tools.yaml`의 각 도구는 `id`, `class`(`read`, `write`, `irreversible`), `scopes`(>= 1)가 필수이며, `name`, `external`, `effects`, `env`, `secrets`, `egress`, `timeout_secs`, `destination`, `input`은 선택 사항입니다.

1. **인가 및 승인:** 브로커가 도구 이름, 리비전, 인자를 고정하고 스코프·위험 등급·속도 제한을 검사한 뒤, 필요한 사람 승인이 완료될 때까지 대기합니다.
2. **격리:** 선언된 `secrets`와 `env` 키(`env` 이름과 값이 고정 리비전 및 현재 리비전과 일치하는지 검증), 그리고 호스트가 주입한 프록시·콜백 URL만 담은 빈 환경에서 호출마다 새 샌드박스를 시작합니다.
3. **호출:** 협상된 MCP 버전과 도구 스키마를 검증한 뒤 호스트 소유의 `params._meta`(예: `{"bot/call-id":"c-17","bot/conversation":{"id":"owner","kind":"cli","thread":null},"bot/generation":4,"bot/principal":"local:owner","bot/profile-id":"personal","bot/run-id":"r-3","bot/trigger":"message"}`, `destination: "reply"` 도구는 `bot/destination` 포함)와 함께 `tools/call`을 전송합니다. `stdout`은 MCP, `stderr`는 크기 제한 및 마스킹이 적용되며 부모 FD는 상속되지 않습니다.
4. **기록 및 종료:** 논리적 호출 ID로 결과를 영속 저장하고 프로세스를 종료합니다. 다운스트림 멱등성 키는 `[profile, run, call(, step)]`을 해시합니다(`generation`과 claim 제외). 안전한 읽기 확인 없이 결과가 불명확하면 호출을 보류(hold)합니다. 읽을 수 없는 응답(형식이 깨졌거나 1 MiB 초과. 로컬 서버의 한 줄에는 한 호출의 그림이 더해질 수 있음)은 `read` 도구면 모델이 보는 도구 오류로, 그 외에는 보류로 처리합니다.

- **식별자, 기원, 대화 위치:** `bot/principal`은 위임·승인·재개 전반에서 인증된 요청자(`local:<account>`, `slack:<ws>/<user>`, `telegram:<user-id>`, `http:<endpoint>/<sub>`, `service:<name>`)를 유지하며 모델이 `_meta`를 위조할 수 없습니다. `bot/trigger`는 근원 기원(`message` — 프라이빗 DM 포함 CLI/Slack/Telegram 사람 입력, `http`, `schedule` — 정적 cron 또는 사용자 예약, `wake`, `unknown`)을 기록합니다. 사용자 답장을 기다리는 대화형 도구는 `message`만 허용해야 합니다. `bot/conversation`은 호스트가 검증한 읽기 전용 대화 위치(`{"id","kind","thread"}`)를 모든 로컬 stdio 도구(`read` 포함)에 전달하며, `destination: "reply"` 변경 도구에만 열리는 `bot/destination`과 분리됩니다.
- **타임아웃 및 한도:** 기본 타임아웃은 `60s`이며, `timeout_secs`는 호스트 `limits.tool_call_max_secs`(기본 `60`, 최대 `900`) 범위 내에서 `1..=900`을 허용합니다(초과 시 활성화는 `tool-timeout-over-cap`, 호출 전 차단은 `tool_timeout_over_cap`). 샌드박스 마감은 `max(300s, timeout + 240s)`, 프록시 터널 마감은 `600s`(`timeout_secs > 600`이면 그에 맞춰 상향)입니다. 에이전트가 `timeout_secs > 60` 도구를 선언하면 VM CLI 루프의 유휴·전체 한도도 기본값 이상으로 확장되며(`max(idle, timeout + 60s)`, `max(total, timeout + 300s)`), 클라이언트가 `text/event-stream`을 수락하면 `/mcp` `tools/call`은 15초마다 SSE `: keepalive` 주석을 스트리밍합니다. 콜백 프레임은 64 KiB 상한입니다. 전송 후 `timeout`은 불명확 상태입니다(쓰기는 자동 재시도 없이 보류; [reliability.md](reliability.md) 참고).
- **입력 스키마 어휘:** 지원 키워드는 `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`, `minItems`, `maxItems`, `minLength`, `maxLength`, `minimum`, `maximum`, `pattern`, `anyOf`, `oneOf`, `allOf`, `title`, `description`, `default` 및 비검증 주석(`$schema`, `$comment`, `examples`, `format`, `deprecated`, `readOnly`, `writeOnly`)입니다. 로컬 `$defs`/`definitions`와 `#/$defs/<name>`/`#/definitions/<name>` `$ref`는 컴파일 시 전개되며(퍼센트 디코딩 후 JSON Pointer `~1`/`~0` 적용), `$ref` 형제 키는 주석 키워드만 허용되고 재귀/외부/누락 참조나 전개 노드 20,000개 초과는 거부됩니다. `pattern`은 `\d`/`\w`/`\s`/`\b`, 인라인 플래그, lookaround가 없는 이식 가능한 Rust 정규식 문법을 사용합니다.
- **외부 전송 및 목적지 선언:** 검색을 포함해 제3자에게 입력을 보내는 모든 도구에는 `external: true`(기본 `false`)를 설정해야 합니다. 프라이빗 메모리를 회상한 뒤 `external` 도구를 호출하면 승인이 격상됩니다. `destination: "reply"`는 원래 대화를 `_meta["bot/destination"]`에 주입합니다. `destination: {recipient: "args.<path>", content: "args.<path>"}`는 인자로 지정된 수신자를 대상으로 하며 도구의 유효 등급을 자동으로 `irreversible`로 승격합니다.

## 사람에게 보내는 그림

로컬 stdio 도구는 봇의 답과 함께 사람에게 갈 그림(화면 캡처, 차트)을 돌려줄 수 있습니다. 모델은 그림의 바이트를 받지 않습니다.

```json
{"type":"image","data":"<base64>","mimeType":"image/png","annotations":{"audience":["user"]}}
```

| 규칙 | 동작 |
|---|---|
| 받는 대상 | `annotations.audience`에 `user`가 든 항목만 받습니다. 그 밖의 이미지는 거부(`result_shape`)하고, 원격 HTTP 서버는 글만 받습니다 |
| 형식 | JPEG, PNG, WebP, GIF. 앞부분 바이트가 `mimeType`과 맞아야 합니다 |
| 크기 | 디코딩 후 장당 ≤ 700 KiB |
| 개수 | 호출당 ≤ 4장, 루트 실행당 ≤ 8장(위임한 하위 실행 포함) |
| `isError: true` | 그림을 버립니다 |

- 한도를 어긴 그림은 빼고 그 이유를 한 줄로 모델에게 알립니다. 글 결과는 그대로이고 호출을 보류하지 않습니다. 글에는 별도 예산이 있으며, 로컬 서버의 한 줄은 1 MiB에 최대 크기 그림 네 장까지 허용합니다.
- 그보다 긴 줄(약 4.6 MiB: 4 MB 그림 한 장이나 700 KiB 여섯 장)은 읽을 수 없는 응답이 되어 호출 전체가 실패합니다. 글도 함께 잃고, `read` 도구는 오류를 돌려주며 그 외 호출은 보류합니다.
- 결과에는 그림마다 `[picture 1 goes to the person with your reply]` 같은 한 줄이 남습니다. 답이 그림을 실을 수 없는 곳(CLI, HTTP, 정적 cron 실행, 다른 대상)에서는 `[picture 1 stays behind: only chat replies carry pictures]`입니다.
- 그림 바이트 안에 선언된 자격 증명 값이 있으면 결과 전체를 차단합니다(`result_credential`).
- 보관과 전송 방식: [reliability.md](reliability.md#도구가-준-그림)와 [gateway.md](gateway.md#도구가-준-그림).

## 다단계 쓰기를 위한 선택적 콜백

여러 외부 쓰기를 수행하는 도구는 `effects: true`를 선언해 `BOT_EFFECT_URL`(`http://bot-effects.invalid/effect`, 추가 `egress` 항목 없이 호출별 프록시가 로컬 처리; 지원 시 양방향 FD 위 NDJSON)에 단계 진행 상황을 기록합니다. 승인은 여전히 호출 경계에서 한 번만 이루어집니다.

```jsonl
{"v":1,"id":"0","method":"effect.status","step":"upload","args":{"file":"summary","target":"inbox"}}
{"v":1,"id":"0","state":"none","send":false}
{"v":1,"id":"1","method":"effect.request","step":"upload","args":{"file":"summary","target":"inbox"}}
{"v":1,"id":"1","state":"started","effect":"e-17","send":true}
{"v":1,"id":"2","method":"effect.status","effect":"e-17","outcome":"confirmed","receipt":"file-17"}
{"v":1,"id":"2","state":"confirmed","receipt":"file-17","send":false}
```

- **`effect.request`:** 인자 다이제스트를 `(call_id, step)`에 묶습니다. 새 단계를 선점하거나 운영자의 `not_executed` 판정을 원자적으로 소비할 때만 `send:true`를 반환합니다. 기존 단계에 다른 인자를 보내면 `conflict`를 반환합니다.
- **사전 승인 호출:** `preapproved`가 설정된 정적 cron 도구([profile-spec.md](profile-spec.md#사전-승인-정적-호출과-지정-사람-승인))는 모든 쓰기에 `args: {"operation":"...","target":"...","params":{...}}`를 보내야 합니다. 새로운 `send:true` 부여는 허용된 `(operation, target)`과 정확히 일치해야 하며 UTC 일일 할당량 1을 소모합니다(범위/할당량 초과/일시 정지는 `denied`, 폐기/교체/이전 정지 세대는 `stale`, 형식 오류는 `invalid`, 유효 Grant 내 인자 불일치는 `conflict`).
- **`effect.status`:** `{step, args}` 조회는 단계를 선점하지 않으며(`none`, `started`, `held`, `rejected`, 또는 `receipt`가 포함된 `confirmed`; 항상 `send:false`), `effect` + `outcome`(`confirmed`/`rejected`/`held`)으로 조회/보고하면 최종 단계 상태를 기록합니다. 단계 조회와 `effect`/`outcome`을 섞으면 `invalid`를 반환합니다. `unavailable` 시 쓰지 말고 상태 조회만 재시도하세요.
- **자격 증명 마스킹 검사:** 영수증, 보류 사유, 단계 이름은 저장 전에 스캔됩니다. 단계 이름에서 자격 증명 유출이 감지되면 `invalid`를 반환하고, 영수증이나 보류 사유에서 감지되면 원본 텍스트를 저장하지 않은 채 `receipt_credential` 또는 `reason_credential`로 단계를 보류합니다.
- **운영자 `not_executed` 판정 이후 복구:** 상태 조회가 `resolution: "not_executed"`를 반환합니다(도구는 `resolution`을 보낼 수 없음).

```json
{"v":1,"id":"7","state":"held","effect":"e-17","resolution":"not_executed","send":false}
```

1. `effect.status{step, args}`를 호출합니다. `confirmed`면 `receipt`를 재사용하고, `rejected`면 종료하며, `started`나 미해결 `held`면 쓰지 않고 외부 시스템에서 확인합니다.
2. `none` 또는 `resolution: "not_executed"`이면 다운스트림 시스템에서 읽기 전용으로 확인합니다(이 지점에서 중단되어도 판정은 소비되지 않음).
3. 여전히 쓰기가 필요하면 `effect.request{step, args}`를 호출하고 **`send:true`일 때만** 쓴 뒤 결과를 보고합니다.

## 모델에 노출되는 내장 도구

프레임워크 예약 도구 ID 23개(`delegate`, `tool.search`, `knowledge.search`, `knowledge.read`, `math.eval`, `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`, `schedule.deliver`, `request.stop`, `skill.inspect`, `skill.create`, `skill.update`, `skill.delete`, `mcp.add`, `mcp.remove`, `access.list`, `access.grant`, `access.revoke`)는 `tools.yaml`에 선언할 수 없습니다.

- `anthropic-api`, `openai-api`, `openai-responses`, `gemini-api` 및 VM CLI 러너는 에이전트 스코프 상한 내에 있을 때 `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`, `math.eval`을 노출하며, `run`만 있으면 되는 `request.stop`도 노출합니다. 직계 자식이 있는 에이전트에는 `delegate`(`{"agent":"main/research","instruction":"Summarize today's agenda"}`)를, 지연 도구 탐색(`tool_exposure: deferred` 또는 16개 초과 `auto`)이 활성화된 경우 `tool.search`를, 프로필 또는 에이전트의 `knowledge/knowledge.yaml`이 검색 가능한 컬렉션(`indexed_graph`, `decision_tree`, `synced_source`)을 선언한 경우 `knowledge.search`/`knowledge.read`를 추가로 노출합니다. `schedule.deliver`는 호스트가 전달 초안 승인용으로 내부 사용합니다. [지시만 보는 에이전트](profile-spec.md#지시만-보는-에이전트)에게는 이 가운데 `delegate`, `tool.search`, `knowledge.*`, `math.eval`만 주고 나머지 호출은 거부합니다.

| 탐색 / 지식 도구 | 등급 | 파라미터 | 동작 |
|---|---|---|---|
| `tool.search` | `read` | `query`(1–512자), 선택 `limit`(`1..=20`, 기본 `8`) | 고정 리비전과 현재 리비전 **모두**에서 인가된 지연 스킬 도구만 검색하며(미인가 도구나 시크릿 미노출), 일치한 도구 스키마를 다음 턴에 결정론적으로 활성화합니다. |
| `knowledge.search` | `read` | `query`(1–1024자), 선택 `kind`, `category`, `as_of_date`(`YYYY-MM-DD`), `limit`(`1..=20`, 기본 `8`) | 이중 시점 유효성, 권한 우선순위, 1~2홉 지배 관계, 1,000자 스니펫 절단 마커를 적용해 호스트 스코프 컬렉션을 검색합니다([선언적 지식](knowledge.md)). 스코프는 모델 인자가 아니라 호스트(`BOT_KNOWLEDGE_SCOPE` 또는 서명 JWT `bot_scope`)에서 도출합니다. |
| `knowledge.read` | `read` | `doc_id`(ID·SKU·별칭, 1–256자), 선택 `collection`, `as_of_date`(`YYYY-MM-DD`) | 동일한 호스트 도출 스코프와 이중 시점 규칙 아래 문서 전문과 지배 재정의·관련 참조를 읽습니다. |
| `math.eval` | `read` | `expression`(1–256자), 선택 `round`(`none`, `floor`, `ceil`, `round`) | 프로세스 내에서 결정론적 고정소수점 산술(`+`, `-`, `*`, `/`, 괄호, 접미 `%`)을 계산하며 검증된 결과가 L1 `TrustedCorpus` 근거로 자동 반영됩니다. |
- 프로필 `super_admins`가 해당 스코프를 보유하면 아래 6개 실시간 관리 도구도 함께 노출됩니다(비슈퍼관리자에게는 숨겨지며 직접 호출 시 `not_super_admin`으로 실패). VM CLI 러너(`claude-cli`, `codex-cli`, `agy-cli`)는 점 표기 이름을 밑줄(`memory_share`, `skill_create`)로 노출하며 API 러너는 요청별로 별칭을 매핑합니다.

| 슈퍼관리자 도구 | 등급 | 동작 |
|---|---|---|
| `skill.inspect` | `read` | 에이전트 트리, 설명, 스킬 바이트 예산(64 KiB 상한), 스킬 목록(또는 단일 스킬 본문), MCP 서버, 비밀 백엔드, 비밀 **이름**(값 제외)을 조회. |
| `skill.create` | `write` | 프로필 전체 또는 에이전트 범위 `SKILL.md`를 생성하고 검증한 뒤 실시간 활성화. |
| `skill.update` | `write` | 기존 스킬의 `description`이나 본문을 수정하고(`tools.yaml`/`tools.lock.yaml` 보존) 검증한 뒤 실시간 활성화. |
| `skill.delete` | `write` | 스킬 폴더를 삭제하고 미사용 도구 스코프를 정리한 뒤 검증 및 실시간 활성화. |
| `mcp.add` | `write` (`external`) | 원격 Streamable HTTP(`tools/list` 자동 잠금) 또는 로컬 stdio MCP 서버를 등록하고 비밀을 암호화 저장한 뒤 검증 및 실시간 활성화. |
| `mcp.remove` | `write` | MCP 서버와 해당 스킬 도구 바인딩, 미사용 스코프를 제거하고(`remove_secrets: true`면 미사용 암호화 비밀도 삭제) 검증 및 실시간 활성화. |

- 관리 변경은 원자적으로 처리됩니다. 검증, 설치, DB 오류가 발생하면 디스크 수정이 롤백됩니다. 성공 시 기존 `bot_grants`를 유지한 채 새 번들과 활성 리비전을 커밋하고 재시작 없이 프로세스 내 레지스트리·러너·샌드박스·결정 게이트를 핫 리로드합니다.
- 비밀 값(`secret_value`, `secret_values`)은 `Redactor`에 등록되고 SOPS(`sops set`) 또는 키체인(`bot/<profile>/<name>`)에 즉시 캐시 플러시와 함께 암호화 저장되며, 평문 파일이나 승인 카드에는 절대 기록되지 않습니다. `BOT_SECRETS=env`에서는 런타임 비밀 쓰기가 거부되므로(`secret_store_failed`), `BOT_SECRET__<PROFILE>__<NAME>`을 미리 설정하고 `secret_value`/`secret_values`를 생략하거나 `sops:<file>` / `keychain`을 사용해야 합니다.
- 브로커는 모든 내장 도구 호출마다 고정 리비전과 현재 권한을 검사합니다. `memory.share`는 소유자가 자신의 DM이나 `bot chat`에서 정확한 본문을 승인해야 합니다. `memory.search`는 턴 시작 회상과 동일한 가시성 및 `private_memory_read` 오염 규칙으로 하이브리드(임베딩 + 어휘) 회상을 수행하며, `query`를 빼거나 비우면 볼 수 있는 기억을 최신순으로 최대 50건 나열하고 더 오래된 것이 있으면 `more`를 붙입니다. `memory.save`(1:1 DM/CLI 비공개 전용, 소유자당 활성 500건 상한, 정확/근접 중복 자동 생략, 선택적 `kind: "core"|"fact"` 및 본인 비공개 항목에 대한 비파괴 `supersedes`)는 `policy.approve`에 `memory.save`가 포함된 경우에만 소유자 승인을 요구하며(승인 통과 후에만 임베딩 계산), 스코프가 허용된 경우 런타임이 간결한 `## Memory` 지침을 주입해 모델이 장기 사실을 능동적으로 저장하도록 돕고, 결과에는 비슷한 본인 비공개 기억을 최대 3개(`similar`: ID, 저장 날짜, 앞 120자, `memory.search`와 같은 순위) 함께 주어 낡은 것을 지우거나 대체할 수 있게 하며, `host.json`의 `memory_judge`를 설정하면 1:1 DM/CLI 사용자 턴의 저장·갱신·삭제 판단까지 자동화할 수 있습니다. `memory.forget`은 1:1 DM/CLI에서 본인 소유 기억 1건을 소프트 삭제합니다(그 기억의 모든 판에서 본문과 임베딩 컬럼을 비우며, `policy.approve`에 `memory.forget`이 포함되면 소유자 승인을 요구). 확정된 거부는 호출 ID 기준으로 결정적으로 재생됩니다([reliability.md](reliability.md)).

### 권한 도구

[`features`](profile-spec.md#기능-대화에서-바꾸는-권한)가 있는 프로필에서 해당 스코프(`access.list`, `access.grant`, `access.revoke`)를 가진 슈퍼관리자에게는 다음 도구도 노출됩니다.

| 도구 | 등급 | 동작 |
|---|---|---|
| `access.list` | `read` | 기능, 사람의 역할·출처·기능별 수준, 최근 두드림(멤버가 아니라 거절된 사람). DM이나 터미널에서만 됩니다. |
| `access.grant` | `irreversible` | `{person, name?, role?, features?: {<id>: "read"\|"write"}}`. `person`은 주체, 기록된 이름(데이터베이스 행 또는 `members[].name`), 또는 마지막으로 두드릴 때의 이름입니다([불분명한 이름](#권한-도구)). 새 사람은 슈퍼관리자가 갖지 않은 역할이 하나뿐이 아니면 `role`이 필요합니다. |
| `access.revoke` | `write` | `{person, features?: {<id>: "none"\|"read"}}`. 낮추기만 하며 `policy.approve`에 없으면 승인 카드 없이 바로 적용됩니다. `features`를 빼면 데이터베이스로 더한 사람은 삭제되고 프로필의 사람은 차단됩니다. |

- **승인:** 주기 카드에는 주체, 이름, 역할, 수준이 바뀌는 모든 기능이 보입니다. 아무도 요청하지 않은 변화(역할 변경, 남아 있던 수준)도 포함하며, 역할이 바뀌면 새 역할보다 높게 남는 수준(`Kept`)도 보입니다. 모델에게 돌려주는 결과에는 바탕 역할이 없습니다. 클릭할 때나 실행할 때 결과가 달라지게 되었으면 새 카드를 다시 요청합니다.
- **누가 쓸 수 있나:** 사람이 메시지로 시작한 실행에서만 됩니다. 예약, 깨우기, 웹훅, API 요청에서는 안 됩니다. 슈퍼관리자는 대상이 될 수 없고 서비스·API 주체는 사람이 아닙니다.
- **불분명한 이름**은 아무것도 바꾸지 않으며, DM이나 터미널에서는 후보와 그 주체를 답합니다. 이름보다 계정(`telegram:<id>`, `slack:<workspace>/U…`)으로 말하는 편이 언제나 확실합니다. 다음이면 불분명합니다.
  - 두 사람이 그 이름을 쓰거나 슈퍼관리자도 그 이름입니다.
  - 숫자뿐이거나 주체가 아닌데 `:`가 있습니다. 또는 Slack 사용자 ID 꼴인데 `profile.yaml`이 준 이름이 아닙니다.
  - 주기에서 두드릴 때 쓴 이름으로만 찾았고, 같은 표면(`telegram`, `slack:<workspace>`)의 프로필 멤버에게 기록된 이름이 없습니다.
  - 거두기에서 대화에서 온 이름(두드림이나 데이터베이스 행)으로만 찾았고, 같은 표면에 다른 프로필 멤버가 있습니다.

### 예약과 후속 깨우기(Wake)

- **대화 예약:** `schedule.create`는 `instruction`, `at`(UTC RFC 3339, 최대 1,830일 이내) 또는 `cron`(5필드 + 선택적 IANA `timezone`), 선택적 `quiet`(기본 `false`; `<quiet>`를 반환한 조용한 실행은 회신 억제), 선택적 `destination: {binding, conversation: {kind, id, thread?}}`을 받습니다. `schedule.list`는 호출자의 활성 예약을 시각 설정, 프로필 시간대의 다음 실행 `next`, 지시문 앞 120자(`task`)와 함께 조회합니다. 호출자가 DM이나 `bot chat`, 또는 그 예약을 만든 대화가 아니면 지시문 대신 `"elsewhere": true`를 주며, 비공개 기억을 읽은 뒤 쓴 지시문을 보여 주면 그 실행도 비공개 읽음으로 표시합니다. `schedule.create`는 같은 분에 실행되는(또는 cron 식과 시간대가 같은) 호출자의 활성 예약을 최대 3개 `with_same_time`으로 함께 돌려주며 같은 규칙을 따릅니다. 그 실행이 아직 비공개 기억을 읽지 않았다면 비공개에서 나온 지시문은 빼고 줍니다. `schedule.cancel`은 `{"id":"<schedule-id>"}`로 취소합니다.
- **앞 요청 멈추기:** `request.stop`(인자 없음, 따로 scope 없이 `run`이면 됨)은 같은 대화에서 지금 요청보다 먼저 시킨, 끝나지 않은 요청자 본인의 요청(대기 열·실행 중·승인 대기)을 운영자 취소와 똑같이 취소합니다. 승인 대기였던 카드는 눌러도 아무것도 실행하지 않습니다. DM은 어느 스레드의 글이든 한 대화입니다. 채널에서는 그 스레드를 먼저 보고, 거기에 본인 요청이 없으면 채널 전체를 봅니다. 터미널과 API 스레드는 서로 구분합니다. 결과는 `stopped` 개수와 각 요청의 첫 60자, 그리고 그 요청에서 이미 무언가를 바꾼 도구(`already_done`, 되돌리지 않음)입니다. 남의 요청, 다른 대화, 뒤에 보낸 말, 예약은 건드리지 않습니다.
- **수신자 규칙:** 기본값은 원래 대화입니다. `schedule.create` 권한이 있는 프로필 멤버는 같은 프로필에 등록된 다른 Slack 채널을 대상으로 지정할 수 있으며, 생성 시 소유자가 수신자와 지시를 승인하고 발화 시마다 `Delivery draft` 카드(`schedule.deliver`)를 승인해야 합니다. CLI 사용자는 현재 대화에만 예약할 수 있고, DM 바인딩은 임의 DM을 대상으로 할 수 없으며, HTTP 및 서비스 주체는 사용자 예약을 관리할 수 없습니다.
- **도구 개시 깨우기(`_meta["bot/wake"]`):** 성공한 비프라이빗 MCP 도구 결과에 `"_meta":{"bot/wake":{"at":"2030-01-01T12:00:00Z","instruction":"Check if files arrived","quiet":true}}`를 포함할 수 있습니다. `effects: true`, 도구 및 현재 요청자/에이전트의 `schedule.create` 스코프, 검증된 선행 단계 영수증이 필요합니다. 원래 대화로 깨우기 1건을 예약하고 모델 출력에서 `_meta["bot/wake"]`를 제거합니다. 외부 효과 이후 깨우기 생성이 실패하면 호출을 보류합니다.

### 처리하지 않은 이벤트 패스 (`bot/pass`)

인증된 Slack **직접 도구 트리거**에서는 도구가 이벤트를 넘겨 브로커가 다음 후보 트리거 또는 폴백 대화로 진행하게 할 수 있습니다(모델, 위임, HTTP, cron, wake 호출에서는 무시 및 제거됨).

```json
{"content":[],"isError":false,"_meta":{"bot/pass":true}}
```

- **엄격한 형식:** 최상위 `_meta["bot/pass"]: true`, 빈 `content`, `isError: false`가 필요하며 `structuredContent`나 추가 `_meta` 키(`bot/wake` 등)가 없어야 합니다. 여분의 필드가 있으면 다음으로 넘어가지 않고 `invalid_pass`로 후보를 종료합니다.
- **선행 부수 효과 금지:** 순수 읽기 이후에만 허용됩니다. 시작/보류/불명확 효과 단계, Outbox 회신, 대기 중인 승인이 하나라도 있으면 `pass_after_effect`로 종료합니다. `effects: true`가 없는 쓰기 등급 도구는 패스할 수 없으며, `effects: true` 도구는 기록된 쓰기가 0건일 때만 패스할 수 있습니다. 호스트는 효과 원장·Outbox·승인 기록으로만 쓰기를 감지하므로 **도구는 모든 외부 쓰기를 `effect.request`로 기록해야 하며 쓰기 후에는 절대 `bot/pass`를 반환해서는 안 됩니다.**
- **커밋 및 프라이버시:** PASS 확정, 호출 종결, 커서 전진, 감사 기록은 서로 다른 후보 호출 ID(`<run>:tool`, `<run>:tool:1`, ...)와 함께 원자적으로 커밋되며, 모든 출력에서 마커가 제거됩니다. `private: true` DM 트리거에서는 `private_pass: true`가 선언된 경우에만 유효한 빈 PASS가 원본 본문과 첨부 파일을 일반 DM 대화로 승격하며, 그렇지 않은 미허용 패스는 프라이빗 원장에 보류됩니다. 도구 오류, 승인 거부, 일시적 실패는 PASS가 아닙니다.
