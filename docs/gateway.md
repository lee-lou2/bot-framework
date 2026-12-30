# Gateway Operations

English | [한국어](ko/gateway.md)

The gateway authenticates CLI, Slack, Telegram, and HTTP requests and validates registered entrances, members, and triggers. Principal and reply conversation come strictly from authenticated identity—request bodies cannot override them. A request ID is returned only after the PostgreSQL intake transaction commits; redeliveries with the same ID converge on the same run ([Reliability](reliability.md)).

Push entrances pin the reply delivery adapter (`transport`) from the authenticated binding (Slack channels and DMs share `slack`; Telegram 1:1 DMs and groups use `telegram`). Outbox workers claim only replies matching their adapter—and their assigned profile/binding scope when split—and re-verify current binding and destination permissions even after claiming. In `--role all`, accepting a request or deciding on an approval wakes the in-process worker, and completing a run wakes the in-process outbox deliverer, immediately (bypassing their 500 ms idle polls), and transiently unsettled outcomes are retried in memory before claiming new rows so Slack/Telegram messages are not duplicated. CLI and HTTP receive answers by polling rather than through the outbox ([Reliability](reliability.md)).

## Host Registry (`BOT_HOST_CONFIG`, JSON)

`host.json` maps profile aliases to OS accounts, services, and executables. Omitting `BOT_HOST_CONFIG` uses built-in demo defaults for example profiles. Custom profiles must register their models and entrances ([Host configuration for a new profile](profile-spec.md#host-configuration-for-a-new-profile)).

Top-level keys: `version` (`1`), `gateway`, `servers`, `models`, `providers`, `egress`, `private_egress`, `super_admins`, `allow_subscription_auth`, `sandbox`, `limits`, `embeddings`, `memory_judge`, `admin`.

- `models` / `providers`: per-profile allowed model aliases bound to `demo`, `claude-cli`, `codex-cli`, `agy-cli`, `anthropic-api`, `openai-api`, `openai-responses`, or `gemini-api`. Upstream endpoints require `https://` URLs with no credentials, query, or fragment (direct API providers also accept `http://` on loopback IP literals, the only case where both `secret` and `auth` may be omitted). Providers accept either static `secret` or host-managed `auth` (`{"kind": "oauth" | "service-account" | "subscription-token", "credential": "<name>"}`), and `claude-cli` also accepts optional `max_tokens` ([Authentication](auth.md)).
- `egress` / `private_egress`: per-profile allowed external `host:port` caps and pinned private/local destination mappings.
- `super_admins` / `allow_subscription_auth`: host-level upper bounds on per-profile super-admin principals and opt-in VM CLI subscription relays (`"claude"`, `"codex"` only; both fold into the activation fingerprint when non-empty).
- `servers`: registers local MCP packages (`root` and command, all ephemeral in `srt`) or remote HTTP servers (`transport: "http"`, `url`, optional `auth` as `bearer` or `oauth`, optional `forward_request_id: true` to attach host-authenticated `X-Bot-Request-Id`). `bot validate` computes server revisions from server files and commands. Tool runners use read-only installs under `BOT_INSTALLS` ([Plugins](plugins.md)).
- `sandbox` / `limits` / `embeddings` / `memory_judge` / `admin`: model VM and sandbox settings (`instance`, `images`, `network` — see [Architecture](architecture.md)), tool limits, optional hybrid memory `/embeddings` and System One `memory_judge` endpoints, and Admin UI/observability settings (`bind`, `hosts`, `max_failures`, `trace`, `logs`, `issues` — see [Admin UI](admin.md)).

The active set binds profile revisions together with authority-affecting host settings (CLI user mappings, Slack teams/channels, Telegram bots, HTTP auth, allowed models/upstreams/secret or managed credential names, server revisions, `egress`, `private_egress`, `super_admins`, `allow_subscription_auth`, VM `images`/network, non-default `limits.tool_call_max_secs`, configured `embeddings`/`memory_judge`, and enabled `admin.trace`/`logs`/`issues`). Secret values are never included. Apply host mapping changes with `bot serve --activate`.

### `gateway` Keys

| Key | Contract |
|---|---|
| `cli.accounts.<alias>` | Exactly one of `{"os_user": "name"}` or `{"uid": 501}`. `cli.socket` must be an absolute path ≤ 100 bytes. |
| `slack.workspaces.<alias>` | `team_id`, optional `app_id` (checked on Socket Mode hello), `channels` (alias → channel ID; `D…` DM IDs forbidden here), `all_channels` (default `false`; allows workspace-wide `channels: true` mention bindings), `dm` (default `false`), optional `receive` (`"socket"` only), and secret **names** `bot_token`, `app_token`. Optional `context_messages` (integer `0`–`50`, default `0` = off) reads the messages around a call, `failure_notice` (single line, ≤ 300 chars) replaces the default failure text, and `ack_after_secs` (integer `1`–`60`, default unset = `20` s) sets the slow-run delay before a 1:1 DM check-in message; none of these three is part of the activation fingerprint. |
| `slack.dm_sent_notice` | Optional single-line copy (≤ 200 chars, no control characters; excluded from activation fingerprint) replacing the default `"Approval request sent via DM"` channel notice after an owner-DM approval card is posted. |
| `slack.note_prefix` | Optional non-whitespace footnote prefix (1–16 printable chars, cannot start with `-`, `*`, `>`, `#`, or an ASCII digit; excluded from activation fingerprint). When set, trailing paragraphs starting with this prefix render in a smaller Slack `context` block; when omitted, replies render unmodified. |
| `telegram.bots.<alias>` | `bot_id` (positive integer verified via `getMe`), `dm` (default `false`; must be `true` for DM bindings), `groups` (default `false`; must be `true` for group/supergroup bindings), and secret **name** `bot_token`. Duplicate `bot_id` aliases are rejected; folds into the activation fingerprint only when non-empty. Optional `failure_notice` (single line, ≤ 300 chars, no control characters; excluded from activation fingerprint) replaces the default `"Sorry, I couldn't finish that request. Please try again."`. Optional `group_context` (integer `0`–`50`, default `0` = off; also excluded) sends recent group messages along when the bot is called. |
| `stop_words` | Up to 20 words or short phrases (≤ 30 chars each) that stop a running task in Slack and Telegram, next to the built-in English ones. Case, spaces, and punctuation do not matter. Excluded from the activation fingerprint. |
| `copy` | The host's own wording for fixed chat texts, as `{"<English text>": "<wording>"}` (single line, ≤ 200 chars; excluded from the activation fingerprint). Covers progress, buttons, stop and approval cards, and click notices; the full list is `TEXTS` in `crates/bot-gateway/src/copy.rs`, and an unknown text is rejected. Lowercase identifiers (tool IDs, argument names, risk and reason codes, principals such as `slack:home/U1`) can be renamed the same way: `{"Approve": "Freigeben", "calendar.delete": "Termin löschen"}`. |
| `http.listen`, `http.remote` | Default `127.0.0.1:8788` (distinct from Admin UI's `127.0.0.1:8787`). Plaintext HTTP: non-loopback binds require explicit `http.remote: true` (default `false`) behind a TLS proxy, else `bot validate` and `bot serve` reject `gateway.http.listen` and bind nothing. |
| `http.endpoints.<alias>` (webhook) | `kind: "webhook"` (or omitted): `issuer`, `audience`, `key` (HS256 secret name), `sync_wait_ms` (default 10s, 1–60000 ms), `max_token_age_secs` (≥ 1). |
| `http.endpoints.<alias>` (OpenAI) | `kind: "openai"`: `keys` (1–16 slots mapping slot → `{secret, subject}`), `wait_ms` (default 120s, 1–300000 ms), `max_active_runs` (default 32, 1–256). Must use a separate alias from webhooks (`v1` is reserved when any OpenAI endpoint is configured). |
| `limits` | `body_bytes` (default 256 KiB OpenAI, 64 KiB other entrances; max 8 MiB), `attachments` (default `8`), `per_entrance_per_min` (default `120`), `per_principal_per_min` (default `30`). |
| `admin_url` | Optional Admin UI URL linked on standard approval cards (unused for Slack owner scheduled-approval DMs). |

Slack workspace receive rules:

- `receive` is optional and accepts `"socket"` only.
- `app_token` is required for Socket Mode.

Never put secret values in `host.json`. Names resolve exclusively under `bot/<profile>/<name>` for the binding-owning profile (no global fallback; identical token values never merge permissions).

## Principals and Entrances

- **Principal format**: `local:<account>`, `slack:<workspace-alias>/<Slack-user-ID>`, `telegram:<user-id>`, `http:<endpoint-alias>/<sub-or-subject>`. Embedded separators cannot spoof another principal.
- **Entrance uniqueness**: no entrance may be bound twice across active profiles (at either alias or resolved ID level). CLI selects an entrance by `(OS user, profile)`.
- **Membership and scopes**: non-members are rejected (Slack and Telegram silently ignore/ack, HTTP `403`, CLI `forbidden`). Requester scopes equal `(union of role scopes) ∩ policy ceiling`; starting an agent run requires `run`. Approvers default to human principals (CLI/Slack/Telegram); HTTP service principals are never approvers.
- **Access by feature**: for profiles with [`features`](profile-spec.md#features-access-changed-from-chat), membership and role scopes include the database's rows and levels. Processes read them again when a profile's version moves (checked every 2 seconds, before each tool call and user schedule, and at once after their own change); a failed read keeps the last rows.
- **Knocks**: a non-member who addresses such a bot (a DM, a mention, or a Telegram reply to it) is noted with principal, unverified display name, last seen, and count, keeping the latest 100 people per profile for 30 days. Group chatter and unmentioned thread replies are never noted. Slack reads a stranger's name (`users.info`) only for these profiles.
- **Triggers**: candidates for the same binding and event (or HTTP method/path) evaluate in `order`; first match wins. Envelope matchers (`body.…`, `conversation.…`) support dot-path lookup and literal equality only.
- **Private triggers**: route exclusively through `PrivateIntake` before standard intake/queueing and never fall back to normal chat on failure. A selected `private_pass: true` trigger returning a valid empty PASS submits the raw text and attachment references to the binding's standard DM intake. Only permanent rejections (format/permission) are acked; in-progress, pre-start retry, conflict, and outage signals stay unacked for redelivery.

## CLI Entrance

- **Mutual peer verification**: uses a Unix domain socket (`0700` dir, `0600` socket) and authenticates the client via **peer UID**. Before sending text, `bot chat` verifies the socket directory is owned by the current user with `0700` permissions (not a symlink), the socket file is owned by the current user, and the peer process UID equals its own UID. Any mismatch fails with exit code `1` (not retry code `3`), blocking socket spoofing in shared directories.
- **Socket path precedence**: `BOT_SOCKET` → `gateway.cli.socket` → `<XDG_RUNTIME_DIR or TMPDIR>/bot-<uid>/gateway.sock` → `$HOME/.local/state/bot/run/gateway.sock` (never shared `/tmp`). If `$HOME` is not an absolute path, startup/client fails naming `BOT_SOCKET`.
- **Wire protocol**: one JSON request line per connection (`{"v":1,"op":"chat","request":ID,"text":…,"profile"?,"thread"?,"wait"?}` or `op:"result"` to re-query/attach) and multiple JSON response lines (`accepted` → optional `state` → `result`, or `error` with fixed `code` and message). Reuse the same request ID across retries (`bot chat` generates one if omitted).
- **Disconnects and auth**: closing the socket does not cancel the run. Current membership is re-checked before emitting any status or result. CLI replies are fetched via polling, not the outbox.

## HTTP Entrance

This section covers JWT webhook endpoints (`kind: "webhook"` or omitted). SDK routes follow [OpenAI-Compatible API](#openai-compatible-api).

Because this entrance serves plaintext HTTP, it binds loopback by default; external traffic requires a TLS reverse proxy and `gateway.http.remote: true`.

- **Route**: `POST|PUT|PATCH|DELETE|GET /{endpoint-alias}{trigger-path}`.
- **Required headers**: `Authorization: Bearer <HS256 JWT>` (verifies `iss`, `aud`, `exp`, `nbf`; `alg: HS256` only; key ≥ 32 bytes) and `Idempotency-Key` (reused on retries).
- **Optional connector headers & claims**: `X-Bot-Thread` (1–128 ASCII `[A-Za-z0-9._:-]`, `400 invalid_thread` if malformed) binds distinct webhook deliveries from an external channel connector to a shared persistent multi-turn conversation thread (omitted defaults to `Idempotency-Key`). An optional HS256-signed `bot_scope` JWT claim carries a host-authenticated per-request knowledge scope (persisted on the root request, inherited by delegated children, included in idempotency conflict detection, and never overriding a static agent `BOT_KNOWLEDGE_SCOPE` env pin). Webhook JSON bodies may also include optional `images` (`[{media_type, data}]`, validated at intake and passed natively to API providers) and optional `user_text` (latest raw user utterance separated from surrounding prompt context for input-scoped guard rules).
- **Routing and auth order**: unregistered aliases return `404` before auth; registered endpoints authenticate before path lookup (`401` with no reason leaked). Auth and intake share one routing table; key cache is scoped by `(profile, binding, revision, secret name)`.

| Response | Condition |
|---|---|
| `202` + `Location` | Default (`accepted`) or `sync` timeout; body `{request_id, state}`. |
| Raw tool `{status, body}` | `sync` mode when tool returns `{status, body}` with `status` ∈ `{200, 201, 204, 400, 403, 404, 409, 422}`. |
| `400`, `401`, `403`, `404`, `405`, `409`, `413`, `415`, `429` (+`Retry-After`), `503` | Bad request, auth, permission, not found, method, same-key payload conflict, body limit, media type, rate limit, or store outage. |
| `502` | `sync` tool output does not match `{status, body}`. |

Status polling (`GET /{endpoint}/_requests/{id}`) returns results only to the originating principal and never starts new tool calls. Response mode (`sync` vs `accepted`) is stored at first intake and preserved across redeliveries and polls even if the trigger changes later (legacy rows without a recorded mode return `accepted`). Current membership and active revision are re-checked before returning any status or result.

## OpenAI-Compatible API

Configure `kind: "openai"` under `gateway.http.endpoints.<alias>` and bind public model names to agents in the profile ([OpenAI model bindings](profile-spec.md#openai-model-bindings)). Discover available model names via `models.list()`.

```python
import os
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8788/v1", api_key=os.environ["BOT_API_KEY"])
model = client.models.list().data[0].id
reply = client.chat.completions.create(
    model=model,
    messages=[{"role": "user", "content": "Show today's agenda"}],
    extra_headers={"Idempotency-Key": "agenda-request-1"},
)
print(reply.choices[0].message.content)
```

- **Idempotency**: reuse the original `messages`, `model`, and `Idempotency-Key` to poll an existing request; use a new key for a new task. If omitted, the server generates a random key and returns it in the `Idempotency-Key` response header (unrecoverable if the first response is lost—always supply a key for requests that may perform external writes). SDK retries sent without a key fail with `400 idempotency_key_required`. Distinct requests with identical bodies are never coalesced.
- **Auth and limits**: every route requires `Authorization: Bearer <API key>` (32–256 ASCII graphic bytes). Key slots map `secret` names to HTTP `subject`s; rotate keys by adding a new slot for the same `subject`, then revoking the old key. Because the gateway reads `SecretStore` per request, rotation takes effect immediately. Current membership applies to model lists, completions, and SSE. Loopback-only by default (`gateway.http.remote: true` + TLS proxy for remote access; no default CORS). Request body cap defaults to 256 KiB (overridable via `gateway.limits.body_bytes` up to 8 MiB; webhooks default to 64 KiB) with a max 10s read timeout (bounded by remaining request deadline).

| Method and Route | Response |
|---|---|
| `GET /v1/models` | Models the authenticated member may run on this entrance (`created` = Unix seconds when the current profile revision was first stored). |
| `GET /v1/models/{id}` | Single authorized model; missing and unauthorized models both return `404`. |
| `POST /v1/chat/completions` | Final answer in `choices[0].message.content` (`finish_reason: "length"` if truncated by output limit; `422 run_failed` if the runner hit the limit without saving a final answer). `stream: true` returns SSE. |

### Conversations and Approvals

- Each request is a standalone conversation: clients resend prior turns in `messages`. The last `user` turn is the prompt; earlier turns pass once in order as context. Client-supplied `system`, `developer`, and `assistant` turns are treated as untrusted user data—the server enforces profile instructions and permissions.
- Approval-gated tools run only after approval by the binding's designated approver (inherited by delegated children). The server verifies approver and delivery route match between intake and the current profile. Slack approvers decide in 1:1 DM; local approvers use the authenticated Admin UI; HTTP keys cannot approve. If the approver is missing, revoked, route changed, or DM delivery fails, the HTTP response reports that the action was not executed.

### Waiting, Polling, and Streaming

- `wait_ms` is a single post-auth deadline covering body read, intake, and waiting (default 120s, range `1..=300000` ms). Work budget is `wait_ms - min(2000, wait_ms / 4)` ms; the remainder is reserved for final permission verification and response transmission. Values of several seconds or more are recommended to avoid `422 request_outcome_unknown`.
- If the run is still active when the wait budget expires, the server re-checks permissions and returns HTTP `200` with `"Request is still in progress. Query again with the same Idempotency-Key and request."`. Once waiting on human approval, it immediately returns HTTP `200` with `"Awaiting approval. Query again with the same Idempotency-Key and request."`. Both keep the run alive.
- Re-POSTing with the same key and body returns current status or final answer; same key with a different body returns `400 idempotency_key_conflict`; unconfirmable store errors return `422 request_outcome_unknown`. Polling requires a key for the original principal and endpoint.
- `stream: true` returns `text/event-stream` (`Cache-Control: no-cache`, `X-Accel-Buffering: no`), emits `: keep-alive` comments at most every 15s while waiting, then streams the assistant role chunk, final answer text chunks, finish reason, and `data: [DONE]` (mid-generation token streaming is not included in this version). Post-open failures send an error object and close.
- `usage` (`prompt_tokens`, `completion_tokens`, `total_tokens`) is returned only when every model call in the run reported input and output counts; otherwise omitted. In SSE with `stream_options.include_usage: true`, regular chunks carry `usage: null`, and a final empty-choices chunk with `usage` precedes `[DONE]` when complete counts exist.

### Supported Request Parameters

| Parameter | Behavior |
|---|---|
| `model`, `messages` | Required. Roles `system`, `developer`, `user`, `assistant`; string or part array (`text` joined with `\n`, plus up to 4 validated base64 `data:image/*;base64,...` `image_url` parts on `user` turns; remote URLs are rejected). Requires at least one `user` turn with non-whitespace text or an inline image in the last `user` turn. |
| `stream`, `stream_options.include_usage`, `n` | Non-streaming by default; `include_usage` valid only with `stream: true`; single choice (`n: 1`). |
| `temperature`, `top_p`, `seed`, `user`, `metadata` | Validated for type/range only; ignored for execution, identity, and audit. |
| `store`, `response_format` | Omitted, `store: false`, and plain text format only (intake/recovery state is stored separately). |
| `max_tokens`, `max_completion_tokens`, `stop` | Per-request limits/stops are unsupported (`400`). |
| `tools`, `functions`, `tool_choice`, audio/files, `logprobs`, etc. | `400 unsupported_parameter` (only profile-authorized tools exist on the server). |

### Errors, Rate Limits, and Retries

Errors follow `{"error":{"message":"…","type":"…","param":null,"code":"…"}}`. `param` reports only server-known field paths (`null` at top level, known parent such as `messages[0]` when nested)—caller-invented names and values are never echoed.

| HTTP | `type` | `code` |
|---|---|---|
| `400` | `invalid_request_error` | `invalid_request`, `unsupported_parameter`, `idempotency_key_conflict`, `idempotency_key_required` |
| `401` / `403` | `authentication_error` / `permission_error` | `invalid_api_key` / `access_denied` |
| `404` / `405` | `invalid_request_error` | `model_not_found`, `not_found` / `method_not_allowed` |
| `413` / `415` | `invalid_request_error` | `request_too_large` / `unsupported_media_type` |
| `408` / `429` / `503` | `invalid_request_error` / `rate_limit_error` / `server_error` | Pre-intake `request_timeout` / `rate_limit_exceeded` (`Retry-After` secs) / `service_unavailable` |
| `422` | `server_error` | `request_outcome_unknown` (poll with same key + body), `run_failed`, `run_cancelled` |

- Hitting `max_active_runs` returns `429` with `Retry-After: 1`; rate limits return ceiling seconds remaining. Polling an already-accepted key consumes no active-run slot.
- **Auth failure limit**: tracked per gateway process by direct peer IP (`X-Forwarded-For` is ignored). Reaching 20 failed `Authorization` attempts in 60s blocks all model/chat requests from that IP for 60s (`429` + `Retry-After`) before key lookup—including valid keys and polls. Missing headers and store outages do not count. Fixed in v2.0; enforce per-user limits at a shared TLS proxy if needed.
- Post-auth accepted runs never return SDK auto-retried `408`/`409`/`429`/`5xx`; uncertain commits return `422` with `x-should-retry: false`. See the official [Chat Completions](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) and [Models](https://developers.openai.com/api/reference/resources/models/methods/list) specs. Future Responses API and token streaming will share this auth, permission, and outcome model and stream only externally safe text in order.

## Slack Entrance

### App Setup

v2.0 receives Slack events and button clicks strictly via [Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/) (HTTP Request URL receive is unsupported). Configure only the rows needed for your deployment:

| Feature | Slack App Configuration | Gateway API / Events Used |
|---|---|---|
| Connection (required) | Enable **Socket Mode**; issue App-Level Token with `connections:write` under **Basic Information → App-Level Tokens**. | `apps.connections.open` (app token); `auth.test` (bot token) to verify team and bot user. |
| Messages & approval cards | Add bot scope `chat:write` under **OAuth & Permissions**; invite bot to target channels. | `chat.postMessage`, `chat.update` (button state updates), `chat.postEphemeral` (click notices). |
| Channel mentions | Bot scope `app_mentions:read`; enable **Event Subscriptions** and subscribe to bot event `app_mention`. | Human [`app_mention`](https://docs.slack.dev/reference/events/app_mention/) posts in registered channels. |
| All invited channels (`all_channels: true`) | Add bot scopes `channels:read` (public) and `groups:read` (private) alongside `app_mentions:read` and `app_mention`; set workspace `all_channels: true` in `host.json` and bind `channels: true` in `profile.yaml`. | Human [`app_mention`](https://docs.slack.dev/reference/events/app_mention/) posts in any invited internal channel, verified live via [`conversations.info`](https://docs.slack.dev/reference/methods/conversations.info/). |
| Surroundings and names (`context_messages`) | `users:read` for names; history scopes `channels:history`, `groups:history`, `im:history` for messages; `channels:read`, `groups:read` for channel names. | `conversations.replies` / `conversations.history`, `users.info`, `conversations.info`. |
| Thread replies (`thread_reply`) | Public: `channels:history` + `message.channels`. Private: `groups:history` + `message.groups`. Invite bot and add `thread_reply` to binding `events`. | Human replies in **bot-participating threads** only ([`message.channels`](https://docs.slack.dev/reference/events/message.channels/), [`message.groups`](https://docs.slack.dev/reference/events/message.groups/)). |
| Reactions (`reaction`) | Bot scopes `reactions:read`, `users:read`; bot event `reaction_added`; add `reaction` to binding `events`. | Active human reactions on `item.type=message` in registered channels ([`reaction_added`](https://docs.slack.dev/reference/events/reaction_added/), [`users.info`](https://docs.slack.dev/reference/methods/users.info/)). |
| 1:1 DMs | Bot scope `im:history`; bot event `message.im`; allow user messages in **App Home → Messages Tab**; set workspace `dm: true` and add DM binding. | [`message.im`](https://docs.slack.dev/reference/events/message.im/) (`type: message`, `channel_type: im`). |
| Approval / stop buttons | Enable **Interactivity & Shortcuts → Interactivity**. | `block_actions` over Socket Mode. |
| Owner DM for channel approvals | Bot scope `im:write` (plus `chat:write` and Interactivity). | [`conversations.open`](https://docs.slack.dev/reference/methods/conversations.open/) to open a 1:1 DM with the owner (works even with DM intake disabled). |
| Reply file attachments and tool pictures | Bot scope `files:write`. | [`files.getUploadURLExternal`](https://docs.slack.dev/reference/methods/files.getUploadURLExternal/) → byte upload → `files.completeUploadExternal`. |
| Inbound inline images | Bot scope `files:read` (plus channel/group/DM history scopes for unmentioned thread-image lookback); raise `gateway.limits.body_bytes` (up to 8 MiB). | Host-pinned downloads from `https://files.slack.com` (and `conversations.replies` when a thread reply has no direct image attachment). |
| Progress indicators & stop (optional) | Bot scope `reactions:write` (for 👀/✅/❌); enable Slack AI App / streaming with `chat:write` and Interactivity for streamed progress and stop cards. | `reactions.add`/`remove`, `chat.startStream`/`appendStream`/`stopStream`/`delete`, `agent_session_stopped`. |

Install (or reinstall after scope changes) the app in the workspace, store bot/app tokens in the profile's `SecretStore`, and configure `team_id`, `channels` (and/or `all_channels: true`), `bot_token`, and `app_token` names under `gateway.slack.workspaces.<alias>`.

### Intake, Approvals, and Delivery

- **Authenticated installation**: one Socket Mode session per `(profile, workspace alias)`. Verifies `app_id` on hello and `team_id` via `auth.test`. Events route only within that profile (no cross-profile fallback). Startup rejects duplicate `app_token` reuse across two profiles. A new or changed active set starts only when Slack and Telegram accept its tokens; a set that already ran starts without one that does not answer, which joins later (retried after 2 s, then up to every 60 s).
- **Event intake**: channel bindings select events via `events` (default `app_mention` only); `thread_reply` and `reaction` match trigger `on.event` values `thread-reply` and `reaction` ([Profile Spec](profile-spec.md)). Workspace-wide `channels: true` bindings accept mentions (and, with `events: [mention, thread_reply]`, replies in threads the bot takes part in) in any invited public (`C...`) or private (`G...`) channel when the workspace sets `all_channels: true` in `host.json`; explicit `channel` bindings in the same profile take precedence, and a workspace with `channels: true` cannot split explicit channel bindings across multiple profiles. DMs accept human `message` events (excluding edits, deletes, bots). A 1:1 chat is one conversation answered at the top level; only replies inside a thread stay in that thread. Request ID `<channel>.<ts>` deduplicates across event types and redeliveries. Ack occurs only after durable commit. Edits, deletes, bot/app messages, self-reactions, wrong teams, unregistered channels (without `channels: true`), and malformed `ts` are ignored.
- **What a request says**: `<@U…>`, `<#C…>`, and link markup become readable names and addresses, forwarded messages and pasted blocks are quoted in the text, and a bare mention, a file, or a forwarded message without any text is a request too. Each file is labelled `[Attachment: name · kind · size · ref slack:<workspace>/<file-id>]` (plus `shown as image N` when the model sees it), so a tool can open it by its reference.
- **Surroundings (`context_messages`)**: the latest messages of the thread, or of the channel or 1:1 chat outside a thread, join the request body as `surroundings` (`name`, `at`, `text`) and reach the model as one untrusted reference block right before the request, without what the history already shows.
  - *Limits*: 24 hours in channels and 7 days in 1:1 chats, 1,000 characters per message, 32 KiB in total within `limits.body_bytes`, newest kept.
  - *Failure*: reading shares the 2.4 s intake budget with names and images. When it fails, the request still runs and the model is told that the surroundings are missing.
- **Unmentioned thread replies**: accepted in threads the bot has posted in or is preparing its first answer in; they run without 👀, progress, or notices (a failure only leaves ❌), and the model may answer with exactly `<quiet>`, which posts nothing, when nobody addressed it.
- **Requests in pieces**: when somebody writes again within 8 seconds in the same conversation and nothing came of their previous request yet (no answer, approval card, or tool that changes something), the new message takes it over: the earlier run ends silently and both texts, images, and files become one request. The earlier request is left out of history, reads included, so the new run does that work (and takes its own pictures) again. The same holds in Telegram; terminal and API requests are never joined.
- **Slack Connect protection (`all_channels: true`)**: every member mention routed through `channels: true`—and every outbox reply or progress stream update sent on that binding—calls `conversations.info` live (no positive cache) and fails closed unless Slack confirms matching channel `id`, non-DM/non-MPIM, `is_ext_shared: false`, `is_shared` and `is_pending_ext_shared` absent or `false`, and matching `context_team_id` (if present). Missing `channels:read`/`groups:read`, external/cross-workspace shared channels, or an unreadable answer log a fixed reason (`channel_ext_shared`, `channel_not_allowed`, `channel_scope_missing`, `channel_unverified`) and reject without running or posting. When Slack does not answer (timeout, rate limit, 5xx), the mention stays unacknowledged so its redelivery is checked again. Explicit `channel` bindings remain explicitly allowlisted and do not call `conversations.info`.
- **Thread replies**: bot participation evidence is `(team, bot ID, profile, binding, channel, root ts)`, recorded only from bot post receipts or authenticated self-posts observed on the socket (never from incoming `thread_ts`). Bot self-posts only record evidence and never trigger runs. Unverified threads ack and skip (`thread_unverified`); evidence store outages remain unacked for retry. Legacy threads prior to this version become eligible once the bot posts in them again (no backfill).
- **Single-intake deduplication**: `app_mention` and `message.channels` may carry different `event_id`s for the same post. Classification uses message content (bot mention wins if `mention` is enabled, else `thread_reply`), so arrival order never changes outcomes. Intake also deduplicates by Slack event identity — `(team, channel, ts)` for posts, `(team, event_id)` for reactions — so redeliveries after binding or profile changes converge on the first run.
- **Reactions**: actor (`event.user`) is requester and must be a profile member; target is `item.channel` / `item.ts`; unmatched reactions ack without intake; `channels: true` bindings also require a non-Connect channel, as mentions do. Trigger body carries fixed fields `reaction`, `emoji` (no skin-tone suffix), `channel`, `item_ts`, `item_user`, with request ID set to Slack `event_id` (identity and evidence are never reconstructed from body).
  - *Human check*: calls `users.info` on **every** member reaction (no positive cache, so deactivated users stop immediately); requires matching `id`, `is_bot: false`, and omitted or boolean `false` `deleted` (`null`/string rejected); excludes self and `USLACKBOT` (`is_app_user` is not a rejection). Non-members never trigger `users.info`.
  - *Fail-closed ack*: missing `users:read`, rate limit, error, 2s timeout, or malformed response logs a fixed reason (`actor_not_human`, `actor_scope_missing`, `actor_unverified`) and acks within Slack's 3s limit without running candidates or fallback chat. Mentions and DMs do not require `users:read`.
  - *Reply thread*: replies in-thread only if the reacted message is the verified root of a bot-participating thread; otherwise replies at channel top level.
- **Passing unhandled events (`bot/pass`)**: direct tool triggers on authenticated Slack events may return `_meta["bot/pass"]: true` with empty `content`. Intake pins matching direct triggers in `order`; each PASS atomically commits verdict, cursor advance, and audit before advancing to the next candidate, falling back once to default chat (first agent-instructing trigger, else binding agent: raw text for mentions/replies, or `{"event":"reaction_added","item_ts":…,"reaction":…}` for reactions). Fallback requires `run` scope verified at chain creation and again on **both current and run-pinned revisions** when the last candidate passes (silently finishes if absent or revoked). Only read-only triage calls may pass ([Plugins](plugins.md)).
- **Attachments**: 3-step external upload (URL → bytes → complete); approval cards and attachments are never combined in one reply. In push conversations (channels/DMs), leading `<attachment name="attachment.md">...</attachment>` blocks in root-agent replies split out into follow-up `text/plain` attachment replies in the same thread (a `.csv` or `.tsv` with non-ASCII text starts with a UTF-8 byte-order mark so spreadsheet apps read it) (if the remaining body is empty, the attachment content becomes the body; delegated children, CLI, and HTTP preserve raw text). A file that cannot be uploaded never takes the text with it ([Pictures From Tools](#pictures-from-tools)).
- **Inbound inline images**: for registered members, Slack DMs, channel mentions, and tracked thread replies download up to 4 attached images (`image/png`, `image/jpeg`, `image/gif`, `image/webp`, plus thumbnail fallback for `heic`/`heif`, >2 MiB, or >4,000 px originals) strictly from `https://files.slack.com` with redirects disabled, magic-byte and dimension validation, and a bounded 2.4 s fetch budget, passed natively to direct API model providers (CLI VM runners receive text only). A request without an image of its own also brings the newest ones posted just before it (the thread, or the last 10 messages of 30 minutes). Images that exceed `gateway.limits.body_bytes` or fail to download are left out, and the text says how many are hidden.
- **Trailing notes**: trailing `※` lines separated from a Slack reply body render in a `context` block (`mrkdwn`) with broadcast mentions neutralized; notes exceeding Slack's 3,000-character block limit stay in the main `markdown` block (or fall back to plain text above the markdown block limit) without truncation.
- **Threaded button notices**: clicking an approval button inside a thread attaches the originating `thread_ts` to `chat.postEphemeral` feedback so notices appear in-thread rather than only at channel top level.

### Progress Indicators and Stop

Standard accepted runs (`Admission::Accepted`) in 1:1 DMs and channel bot mentions display live progress and support in-thread cancellation (`crates/bot-gateway/src/slack/ux.rs`, `crates/bot-gateway/src/slack/ux/cards.rs`, `crates/bot-gateway/src/slack/ux/stop.rs`, `crates/bot-gateway/src/slack/ux/stream.rs`). Unmentioned `thread_reply` runs show nothing but can be stopped; `reaction_added` and private DMs have neither.

- **In-memory watch**: tracks runs for up to 30 minutes (`WATCH_LIMIT`). After a gateway restart, expiry, or completion, Agent stop buttons do nothing (stop words still work, because they look in the store), and stale confirmation card buttons update to `STOP_GONE` (`"This task has already finished or the prompt has expired."`).
- **Progress display**: reacts with 👀 (`eyes`), streams progress summaries via `chat.startStream` / `chat.appendStream` / `chat.stopStream` (marking the `task_update` complete before `chat.delete`), and replaces 👀 with ✅ (`white_check_mark`) once every reply is confirmed or ❌ (`x`) on failure/cancel. A run that died gets one `failure_notice` where it was asked; a reply that was refused or may not have arrived gets ❌ and one notice saying so. A 1:1 chat outside a thread cannot stream: a request running longer than `ack_after_secs` (default 20 seconds) shows a plain check-in message (`"⏳ {doing}"`, customizable via `gateway.copy`) instead, deleted before the answer (fast runs finishing earlier show none). When multiple requests overlap in one thread, only one progress card is shown at a time; completing a run closes its card while keeping `session_status: "processing"` and hands off sequentially to the next active run until every run finishes. Strictly decorative (API failures never block runs or delivery) and shows only fixed status copy, agent short names, and tool names—never user text, secrets, args, or drafts.
- **Stop paths**: (1) Slack Agent stop button (`agent_session_stopped`) posts a confirmation card; (2) a stop word alone (`"stop"`, `"cancel"`, `"abort"`, `"halt"`, `"stop please"`, `"cancel please"`, and `gateway.stop_words` — requires bot mention in channels, no mention in 1:1 DMs; an unmentioned one that `thread_reply` admits reaches only the sender's requests in that thread; extra text starts a new request) stops the sender's unfinished requests in that thread or 1:1 chat, or in the whole channel when none is in the thread, or else, for an `admin`/`owner`, those of others in the thread, and the answer names what it stopped when that was elsewhere and which tools had already changed something (a schedule it made goes on); with nothing running, or when a later request of theirs was already answered ("stop" may mean the schedule it just made), it is an ordinary request; (3) confirmation card buttons **Stop here** (`bot_stop_confirm`) and **Continue** (`bot_stop_continue`) finalize the action.
- **Authorization and execution**: only the requester or a member with `admin`/`owner` role on the current revision may stop (others receive an ephemeral notice via `chat.postEphemeral`). Confirmed stops call `RunAdmin::cancel` across the run and child tree, audit `slack_user_stop`, and post the stopped card with ❌. If the run finished before confirmation, it reports completion instead.

## Telegram Entrance

Telegram support uses Bot API long polling (`getUpdates`, `allowed_updates: ["message", "callback_query"]`) for **1:1 DMs** (`dm: true`) and **group/supergroup mentions or bot-replies** (`groups: true`). Broadcast channels and webhooks are unsupported.

- **Bot setup & verification**: create a bot with `@BotFather`, store its token in the profile's `SecretStore`, register `gateway.telegram.bots.<alias>` (`bot_id`, `bot_token`, `dm: true`, optional `groups: true`) in `host.json`, and bind `{id, adapter: telegram, bot: <alias>, dm: true, agent}` and/or `{id, adapter: telegram, bot: <alias>, groups: true, agent}` in `profile.yaml`. Startup calls `getMe` to verify `bot_id` (and capture `@username`), runs one poller per `(profile, bot)`, and rejects duplicate tokens or bots shared across profiles. Never share a bot token with another process or webhook; on HTTP `409 Conflict`, the poller logs an error and stops immediately without calling `deleteWebhook`.
- **DM & group intake, context, and ordering**:
  - *Private DMs*: accepts human `message` updates where `chat.type == "private"` and `from.id == chat.id` (bots and non-members are ignored).
  - *Groups & supergroups*: accepts human `message` updates where `chat.type` is `"group"` or `"supergroup"` and `chat.id < 0` only when the message explicitly mentions `@<bot_username>` (via `entities`/`caption_entities` `mention` or `bot_command`) or directly replies to the bot's own message (ignoring `forum_topic_created` service stubs). Forum topics (`is_topic_message: true` + `message_thread_id`) isolate conversation history and replies per topic; non-forum groups share history per group chat.
  - *Quoted replies, message IDs, & inbound attachments*: Telegram request bodies include `text`, `message_id`, `sender_name` (first and last name, else username; cleaned of control characters and brackets, ≤ 64 chars), and (when replying) `reply_to_message_id`. Anyone can pick any `sender_name`: it only labels prompts and is never used for authorization, so do not `match` triggers on it. When a user replies to another message (`reply_to_message` / `quote`), the quoted message (≤ 4,096 characters) is prepended to the user text as untrusted. Incoming files are labelled like Slack's, with the reference `telegram:<bot>/<file_id>`, and need no caption.
  - *Pictures and albums*: up to 4 pictures (≤ 2 MiB each) reach direct API model providers: the message's own, those of the message it replies to, or else the last ones a member or anyone else posted in that room within 30 minutes. Parts of an album are joined into one request.
  - *Ordering*: request ID `tg.<chat_id>.<message_id>` deduplicates redeliveries within the active binding; updates process sequentially and advance `offset` only through settled updates.
- **Group context (`group_context`)**: with `1`–`50`, the gateway remembers that many recent messages per bot, chat, and forum topic wherever a `groups: true` binding applies.
  - *What travels*: when a member calls the bot, the remembered messages join the request body as `surroundings`, exactly as in Slack: one untrusted reference block right before the question, oldest first, without what the history already shows. They come from anyone in the chat, members or not; other bots' messages are skipped.
  - *Limits*: 24 hours, 1,000 characters per message (flattened to one line), and 32 KiB in total within `limits.body_bytes`, newest kept.
  - *Lifetime*: messages stay in gateway memory (lost on restart) and reach the database only inside a request.
  - *Telegram setup*: bots receive unmentioned messages only as a group admin or with privacy mode off (`@BotFather` → `/setprivacy`, then remove and re-add the bot to the group).
- **Progress feedback (`👀` + typing)**: accepted runs react immediately with 👀 via `setMessageReaction` (best-effort) and send `sendChatAction("typing")` (with `message_thread_id` in forum topics). Typing stays on while a delegated child works and pauses while an approval or operator hold waits for a person. On confirmed completion, the reaction swaps to 👍 (`Succeeded`) or clears (`Dead` / `Cancelled`).
- **Failure notice**: when a run started by a human message ends `Dead`, the requester gets one short notice (`failure_notice`), sent as a reply to the original message in groups. Cancelled and scheduled runs send none. Runs are watched in memory for up to 30 minutes, so a gateway restart in between or a later failure sends no notice. A reply that was refused or may not have arrived gets a notice of its own instead of 👍.
- **Stop words**: a stop word alone (`stop`, `cancel`, `gateway.stop_words`, …) cancels the sender's unfinished requests in that topic, or in the whole group when none is in it, through `RunAdmin::cancel` (audit reason `telegram_user_stop`) and answers in one line, naming them when there were several and the tools that had already changed something (as on Slack, one older than an answered request is left to an ordinary request); with none of their own, an `admin`/`owner` stops those of others in the topic. In groups it must call the bot. With nothing running it is an ordinary request.
- **Plain-text replies, attachments, and DM-only approvals**: `TelegramSender` claims `PushTransportId::TELEGRAM` (`telegram`) outbox rows, normalizes Markdown into clean plain text, and sends with `parse_mode` omitted and link previews disabled (UTF-16 chunks ≤ 3,800 units; group replies attach `reply_parameters` and `message_thread_id`). Image attachments (`image/jpeg`, `image/png`, `image/webp` ≤ 10 MB) upload via `sendPhoto` (falling back to `sendDocument` on HTTP 400); other files upload via `sendDocument` (multipart). A captioned upload that is refused, or whose outcome is unknown, sends the text on its own with a line about the file ([Pictures From Tools](#pictures-from-tools)). DM-origin approval cards render inline **Approve** / **Deny** buttons (`bot:a:<nonce>` / `bot:d:<nonce>`); group-origin approval cards are never posted to the group — `TelegramCardDeliverer` delivers them strictly via 1:1 owner DM and posts only `DM_SENT_NOTICE` in the group, binding clicks to the confirmed DM receipt. Oversized approval cards link to `gateway.admin_url` without inline buttons. Bot tokens are never logged in URLs or error descriptions.

## Pictures From Tools

A root run of a push conversation (Slack, Telegram) that finishes with a normal answer sends the pictures its tools handed over ([Pictures for the Person](plugins.md#pictures-for-the-person)), delegated children's included, in call order, named `picture-1.png`, `picture-2.jpg`, and so on.

| Case | What is sent |
|---|---|
| One picture, no other attachment | A text of up to 950 UTF-16 units shares the reply with the picture: Telegram shows it as the caption, Slack posts it as the file comment (`mrkdwn`). A longer text is its own reply, followed by the picture |
| More pictures, or other attachments | The text first, then the other files, then the pictures, one to a reply, within 16 replies per run and 1 MiB per reply |
| `<quiet>` answers, failed, cancelled, or superseded runs, answers a guard replaced with its fallback | No pictures |
| CLI and HTTP answers, another destination | Text only, with a line saying the pictures were not sent |
| Slack: the upload fails before `files.completeUploadExternal` (refused, rate limited, lost connection, over 60 s), or Slack refuses that call | A text goes on its own and says a file is missing. A file without text is tried again or, when Slack refuses it (no `files:write`, say), gives way to that line, once per run. An unknown outcome of that call is held like any other reply |
| Telegram: the captioned upload is refused | The text goes on its own and says a file is missing |
| Telegram: the captioned upload's outcome is unknown (5xx, lost connection, over 60 s) | The text goes on its own and says a file may not have been attached; if the upload did arrive, the text shows twice |

## Secret Stores and Commands

`BOT_SECRETS` selects the secret backend:

- `env` (default, dev): reads `BOT_SECRET__<PROFILE>__<NAME>` (`-` replaced by `_`).
- `keychain` (macOS): service `bot/<profile>`, account `<name>`.
- `sops:<file>`: reads `bot.<profile>.<name>` from `sops --decrypt` JSON output.

Handles are pinned to one profile at creation and cannot read other profiles. Processes preload all declared secret names into the redactor at startup and refresh every `BOT_SECRETS_REREAD_SECS` (default `60`; `0` disables—raise for `keychain` shelling out to `security` or `sops` 30s cache). Runtime roles accept only redaction-wrapped stores (`Observe.secrets`); raw stores do not compile.

### CLI Commands

| Command | Behavior |
|---|---|
| `bot validate` | Offline validation (no DB/Slack) of profiles, host registry, entrance uniqueness, required secrets (declared, tool, remote HTTP bearer, entrance, observability, and allowed `claude-cli`/`codex-cli`/`agy-cli`/`anthropic-api`/`openai-api`/`openai-responses`/`gemini-api`, `embeddings`, and `memory_judge` keys—missing keys report name and env var), HTTP key length (≥ 32 bytes), memory seed body limit (8 KiB), agent `builtin` compatibility, declarative `knowledge/knowledge.yaml` lint, `guard.yaml` compilation, and tool server installs. Prints activation and server revisions only when all checks pass. |
| `bot chat [--profile P] [--thread T] [--request-id ID] [--no-wait] "text"` | Sends a chat request (e.g., `bot chat --profile personal "Show today's agenda"`, `bot chat --profile personal --request-id walk-1 "Delete the walk event"`). Re-attach after disconnect with `bot chat --profile P --attach --request-id ID`. Exit code `3` is retryable. Escapes terminal control characters (ESC, C1, BEL, CR, DEL, etc.) as `\u{1b}`-style literals so model/tool output cannot trigger OSC 52 clipboard writes, title changes, or screen clears (`\r\n` normalizes to `\n`). |
| `bot map [--json] [--profile P]` | Prints structure map (names, classifications, and counts only). |
| `bot init <name> [--template personal\|team\|company] [--dir <dir>]` | Scaffolds `<name>/` (`host.json` with demo model + current OS user CLI account, plus `profiles/<name>/`) passing `bot validate`. Lowercase alphanumeric + hyphen names; never overwrites or follows symlinks; validates in a `$TMPDIR` copy before atomically moving a temp dir under `--dir` (opened once with final umask permissions); ignores `BOT_*` env vars. |
| `bot add agent <lineage> [--dir <dir>]` · `bot add skill <name> [--agent <lineage>] [--dir <dir>]` | Scaffolds `AGENT.md` or `SKILL.md` (`main/cs` → `agents/cs/` with `parent: main` in v2, or `agents/main/agents/cs/` in frozen v1; omitting `--agent` creates a profile-wide skill). Naming a skill `skill-creator` generates the full super-admin live-management `SKILL.md`. Never creates `tools.yaml` or edits `profile.yaml`. Rejects missing parents, duplicates, or visible skill-name collisions; operates relative to one opened dir fd and cleans only empty dirs on failure. |
| `bot add tool <skill>.<tool> [--class read\|write\|irreversible] [--server <alias>] [--agent <lineage>] [--dir <dir>]` | Creates or appends to `<skill>/tools.yaml` (defaults: `--class read`, `--server` existing server or skill name) after validating `tools.schema.json` and lock rules. Never edits `profile.yaml` or `host.json`; prints required `servers`/`roles`/`policy`/`approve` snippets. Rejects invalid names, reserved built-in IDs, duplicates, missing/ambiguous skills, server mismatches, and symlinks ([First Tool](first-tool.md)). |
| `bot access list --profile P` · `bot access grant --profile P --person X [--name N] [--role R] [--feature <id>=read\|write]…` · `bot access revoke --profile P --person X [--feature <id>=none\|read]…` | Recovery without chat: reads or changes database-kept access ([Features](profile-spec.md#features-access-changed-from-chat)) against `BOT_DATABASE_URL`, loading `BOT_PROFILES` and the host config, with the same checks as the chat tools and no approval card. Changes are audited as `cli:uid:<uid>`; a running `bot serve` picks them up within 2 seconds. |
| `bot doctor [--host <host.json>] [--profiles <dir>] [--check-db]` | Summarizes host config, model providers, tool servers, profiles, entrances, required secret **names**, and DB URL config in English using runtime validators (offline by default: no network, migrations, or server spawns; remote DNS/connect unchecked; `sops` marked `SKIP`). `--check-db` runs a 5s read-only DB ping. Never prints secret values, DB URLs, or raw DB errors; `SKIP` ≠ `PASS`; exits `1` on any `FAIL`. |
| `bot mcp sync <skill-dir>` | Fetches `tools/list` from a local `stdio` server (run inside `srt` with zero egress and zero secrets) or remote `transport: "http"` server for tools declared in `tools.yaml` and writes deterministic `tools.lock.yaml` (name, description, input schema, sha256) after lexical and secret-leak checks. Broker verifies hashes before calling ([Plugins](plugins.md)). |
| `bot profile-bundle put <profile-dir>` | Backfills a historical profile directory bundle into the store when `bot serve` cannot restore a revision still referenced by in-flight work. Self-hashed, ignores host registry, immutable (delete corrupt rows manually before re-putting). |
| `bot serve --role <roles> [--activate]` | Startup sequence: validate → read-only active revision check → store current bundles and restore historical revisions needed by in-flight runs, resumable dead letters, pending cards, static cron windows, and active user schedules → run role checks and bind listeners → atomically commit active revision + `bot_store::check_seed` memory seeds → open intake. Failures before commit leave active revision, runs, cards, and attempts untouched. Joins silently if identical, bootstraps if empty, and CAS-swaps only with `--activate`. |

### Environment Variables and Logging

| Variable | Purpose |
|---|---|
| `BOT_PROFILES`, `BOT_HOST_CONFIG` | Profile root directory and `host.json` path (demo config if unset). |
| `BOT_DATABASE_URL`, `BOT_DB_MAX_CONNECTIONS` | PostgreSQL DSN and pool cap (default `10`, range `1..=200`). |
| `BOT_SOCKET`, `BOT_INSTALLS` | CLI Unix socket override and read-only tool server install root. |
| `BOT_SECRETS`, `BOT_SECRETS_REREAD_SECS` | Secret store backend and redactor refresh interval in seconds (default `60`, `0` disables). |
| `BOT_ADMIN_TOKEN_FILE` | Absolute path (`0600`) for headless Admin UI operator secret delivery. |
| `BOT_LOG`, `BOT_LOG_FORMAT` | Log level (`error`, `warn` default, `info`, `debug`, `trace`) and stderr format (`text` default, `json` line-delimited `{ts_ms, level, target, message, fields}`). |

Intake, delivery, and approval emit `bot_core::trace` spans (`bot.private` marks private DMs) carrying only identifiers and vocabulary codes—never bodies, args, nonces, or receipts. `BOT_LOG` applies only to workspace crates: external HTTP/WebSocket/TLS crates cap at `warn` and `sqlx` is disabled completely so `trace` never leaks raw frames, private DM text, or unknown DSN params (`crates/bot-cli/src/logging.rs`). When `admin.logs` is enabled, filtered logs also ship to OTLP `/v1/logs` (`admin.logs.level` bounded by `BOT_LOG`); when `admin.issues` is enabled, errors, panics, and abnormal failed spans report to the issue tracker.

## Running Roles

`--role all` starts `gateway`, `scheduler`, `worker`, and `admin` together (the only valid `--role` values are `all`, `gateway`, `scheduler`, `worker`, and `admin`). Split deployments share PostgreSQL and the same active set.

- **Gateway**: handles intake and delivery. Private DM triggers require the target tool's `srt` runner and per-profile `private-intake` fingerprint key; raw text goes only to the designated tool, and uncertain outcomes become operator holds.
- **Worker**: runs models, the embedded tool broker, `HostKnowledge` (compiling and reading read-only SQLite sidecars under `$BOT_INSTALLS/knowledge`), and `HostGuard` (enforcing deterministic L1 guardrails before committing answers). Refuses to publish an active revision if any allowed model alias (`claude-cli`, `codex-cli`, `agy-cli`, `anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`, excluding keyless loopback) or configured `embeddings` / `memory_judge` endpoint lacks its provider key. Missing tool secrets warn by name only; calls fail before opening approval cards and audit `secret_missing` (`bot validate` reports both; see [Reliability](reliability.md)).
- **Scheduler**: enqueues due runs. Static triggers commit atomically with the active revision and memory seeds regardless of which role publishes. Removed trigger windows close at switch time while prior occurrences stay in their window ([Profile Spec](profile-spec.md)).
- **Admin**: defaults to `127.0.0.1:8787` (HTTP intake defaults to `127.0.0.1:8788`). Authenticated data responses re-verify the active set right before sending (`503` + fixed error code on drift/outage; see [Admin UI](admin.md#startup-sequence)).

Slack buttons and the Admin UI share the same broker approval path. If an external tool's install revision cannot be verified, the approval card stays pending and returns a transient error.

### Slack Scheduled Destinations

Any channel registered in the profile is selectable as a schedule destination (remove from registry to restrict) by members with `schedule.create`. Slack users may specify registered channels by alias, channel ID, or canonical route; CLI targets only the origin conversation; HTTP principals cannot invoke user schedule tools.

1. **Creation**: pins binding and `team_id/channel_id` from the registry; the owner must review and approve route, thread, and instruction (no live Slack channel membership lookup).
2. **Fire**: re-verifies the route against the current registry. Removed routes close the schedule and notify the origin once; transient errors retry.
3. **Delivery**: quiet runs returning `<quiet>` with no attachments suppress origin replies; explicit-destination drafts require separate owner approval (`Delivery draft`), re-checked before outbox enqueue and again by the Slack adapter before posting by channel ID ([Reliability](reliability.md)).

For all Slack channel-origin approvals (general tool calls, delegated children, and schedules), v2.0 opens a 1:1 DM with the owner via the channel binding's Slack installation (reusing the DM if the origin is already a DM), includes a link back to the originating channel thread in the DM card, and posts a single fixed notice in the channel after confirming DM delivery. This path is approval-only and never changes normal reply routing or DM intake ([Reliability](reliability.md)).

### In-Flight Model Requests During Deployments

VM CLI workers (`claude-cli`, `codex-cli`, `agy-cli`) bind a relay on the anchor VM gateway address and pass the listening port to the model VM. Before each upstream request, the relay checks the active set (`403` stale, `503` outage/timeout—never sends upstream). Open streams re-check every 1s and must resolve within 10s of the first scheduled check or terminate with a fixed error event ([Architecture](architecture.md), [Reliability](reliability.md)).
