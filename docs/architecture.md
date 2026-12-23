# Architecture

English | [한국어](ko/architecture.md)

One binary loads declarative profiles, routes each request to its target agent, executes tools through a single broker gate, and delivers replies back to the originating conversation.

For example, when a local CLI user asks for today's agenda, the gateway verifies identity and commits the request to PostgreSQL, a worker claims it for `main`, and when the model requests `agenda.list`, the broker checks permissions and runs the sandboxed tool. Scheduled triggers can invoke tools directly along the same broker path.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="diagrams/runtime-architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="diagrams/runtime-architecture-light.svg">
  <img alt="Bot Framework runtime architecture and trust boundaries" src="diagrams/runtime-architecture-light.svg" width="100%">
</picture>

<details>
<summary>Text flow diagram (Mermaid)</summary>

```mermaid
flowchart LR
  G[Gateway] -->|Accept TX| D[(PostgreSQL)]
  S[Scheduler] -->|Schedule TX| D
  subgraph worker [Worker Process]
    W[Worker]
    B[Broker]
    K[HostKnowledge]
    L1[HostGuard]
  end
  D --> W
  W <--> K
  W <--> L1
  B <--> K
  W --> A[Model Sandbox]
  A -->|Relay HTTP| B
  W -->|Direct tool call| B
  W -->|API / Embed / Judge| M[AI APIs]
  B -->|stdio| P[MCP Tool Sandbox]
  B -->|Streamable HTTP, exact host:port only| R[Remote MCP Server]
  P -->|Allowed hosts| E[External API]
  P -. Optional step receipts .-> B
  B -->|Model proxy / Embed| M
  B <--> D
  W -->|Finish & outbox| D
  D -->|Reply to origin| G
```

</details>

## Runtime Roles

Start all four roles together on one host with `bot serve --role all`, or split them across processes using `--role gateway`, `--role scheduler`, `--role worker`, or `--role admin`. The broker runs inside the worker process.

- **Gateway:** Verifies and normalizes CLI, Slack, Telegram (DM and groups), and HTTP (OpenAI-compatible and signed JWT webhooks with `bot_scope` and `X-Bot-Thread`) requests into identity, profile, request ID, and reply target, then acknowledges only after PostgreSQL commits. Reads its own adapter credentials from `SecretStore` to deliver outbox replies.
- **Scheduler:** Commits runs on each due schedule tick.
- **Worker:** Claims queued runs and dispatches either a model turn or a direct tool call. Child delegation carries the original principal and reply target with narrowed scopes; the parent releases its lease while waiting and resumes on child completion, failure, or cancellation.
- **Broker:** Single authorization, approval, and audit gate (`Broker::call`). Launches local MCP servers in `srt` or connects directly to host-registered remote Streamable HTTP servers ([MCP Tools](plugins.md)). Also proxies upstream model calls for VM-hosted CLIs.
- **Store & Admin:** `bot-store` persists intake, queues, memory, approvals, receipts, and outbox rows in PostgreSQL. `bot-admin` serves the axum Admin UI/API scoped to caller permissions and exports OTLP traces/logs (linking request, child, attempt, and tool IDs) plus Sentry-compatible issues without affecting ledger durability if collectors fail.

Every role reads profiles through one catalog that lays the database's access rows over snapshots declaring [`features`](profile-spec.md#features-access-changed-from-chat); activation, profile bundles, grants, and static schedules use the profile as written.

The eight core concepts — **profile** (isolation unit), **agent** (role folder), **skill** (instructions + tools), **gateway** (ingress/egress), **trigger** (activation condition), **run** (unit of work), **broker** (tool gate), and **effect** (external write) — plus crate-specific code names are mapped in the [Glossary](glossary.md).

### How VM-Hosted Model CLIs Connect to the Broker

In VM CLI mode (`claude-cli`, `codex-cli`, `agy-cli`), the worker keeps a host-only network alive via a shared anchor VM and passes the relay listener's real IP and TCP port to the model VM's trusted `bot-init`. Because the private network can reach other host ports and peer VMs, `bot-init` installs the VM firewall first, drops privileges, and then launches the pinned model CLI. Every relay request is authenticated with a session token bound to the run's active lease (`claim`) and pinned to that alias's wire protocol.

The worker assembles static prompt sections first (agent instructions, skill bodies, `## Knowledge Guide` from `GUIDE.md` when `knowledge/knowledge.yaml` is active, `## Knowledge` for `inline_cached` collections or plain `knowledge/*.md` static docs, and `## Deferred Tools` when `tool_exposure` defers skill tools behind `tool.search`) followed by per-request sections (host-authenticated `## Request Context` — channel/origin, conversation/thread/message identifiers, HTTP route or API model, requester, and attachment refs, inherited by delegated children — and reference clock framing under `## Current Time`, always emitted for both plain and declarative-knowledge runs) into read-only `/bot/AGENTS.md` so provider KV caches stay warm across turns (loaded via `--append-system-prompt-file /bot/AGENTS.md` on `claude-cli` and auto-loaded from `/bot` on `codex-cli` and `agy-cli`, with `agy-cli` spilling tool schemas into stdin when needed to stay within its 24 KB rule limit). Recalled memory is member-editable, so it is tagged with provenance and injected into user input rather than trusted system instructions. A [brief agent](profile-spec.md#brief-agents) gets the static sections, the request facts and its instruction only: no attachment refs, history, surroundings, memory or preferences.

Conversation history (up to 20 runs and 64 KiB) labels each earlier user message with `[name · MM-DD HH:MM]` in the profile time zone, so the model can tell who spoke and how long ago. The time is the host's accept time on every channel; the name comes only from Telegram, is self-chosen, and appears as `requester_name` (marked unverified) beside the authenticated `requester`. Agent replies carry no label, and OpenAI-compatible API runs use only the caller's own turns.

| CLI Runner | Model Relay Route | Tool Relay & Auth | Recovery & Resume |
|---|---|---|---|
| `claude-cli` | `POST /v1/messages` (`Anthropic`, `ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY`) | `POST /mcp` via `/work/mcp.claude.json` (`Bearer ${RELAY_TOKEN}`); matches `_meta["claudecode/toolUseId"]`. | Audited JSONL session tail + `--resume` with broker-recalled tool outputs. |
| `codex-cli` | `POST /v1/responses` (`OpenAiResponses`, `Authorization: Bearer ${RELAY_TOKEN}`) | `POST /mcp` via `mcp_servers.relay.bearer_token_env_var="RELAY_TOKEN"`; matches `_meta["callId"]`. | Audited rollout JSONL tail + `codex exec resume` with broker-recalled tool outputs. |
| `agy-cli` | `POST /v1beta/models/<model>:streamGenerateContent` / `:generateContent` (`Gemini`, `GOOGLE_GEMINI_BASE_URL` / `GEMINI_API_KEY`) | `POST /mcp` via symlink to RAM-only `/tmp/mcp_config.json` expanded by `bot-init` from `/work/mcp.agy.template.json`; broker matches `call_mcp_tool` plans FIFO by `_meta["progressToken"]`. | Broker commits `cli-group-*` / `cli-use-*` directly; park/resume settles ledger slots and launches a fresh session with rendered exchanges. |

In every CLI mode, the broker injects the real upstream provider key only on the outbound proxy hop, verifies the active claim on tool listing as well, matches every `/mcp` call against broker-observed model turns before assigning deterministic call IDs, and revokes only tokens it issued on worker shutdown. ([Reliability](reliability.md))

## Host Configuration & Model Execution

In `BOT_HOST_CONFIG`, `models` declares allowed model aliases per profile, and `providers` defines how each alias runs — for example `{"models":{"personal":["assistant"]},"providers":{"assistant":{"kind":"demo"}}}` for the account-free local demo. VM CLI providers (`claude-cli`, `codex-cli`, `agy-cli`) require upstream `model`, HTTPS `endpoint`, and profile secret name `secret`, with optional `effort` (`low`, `medium`, `high`, `xhigh`, `max`; defaults to `medium`). Any non-demo provider may also set optional `fallback` to another provider alias (acyclic chain, max depth 8); fallback targets enter the activation fingerprint, secret validation, and VM image checks, and the worker falls back only when switching preserves zero-duplicate-effect safety (zero committed ledger steps across `Loop` runners, or checkpointed `Step`-to-`Step` handoff).

### Choosing a Model Runner

Use direct API runners (`anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`) by default for chat and broker tools. Use VM-hosted CLI runners (`claude-cli`, `codex-cli`, `agy-cli`) in an Apple `container` VM when you want a CLI agent harness (or `claude-cli` when an agent declares `builtin: [read]` for isolated `/bot` file reads).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="diagrams/model-execution-paths-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="diagrams/model-execution-paths-light.svg">
  <img alt="Comparison of direct API and disposable VM model execution paths" src="diagrams/model-execution-paths-light.svg" width="100%">
</picture>

| Runner | Worker Host | Model Process | Provider Key Handling | Available Built-in Tools |
|---|---|---|---|---|
| `anthropic-api`, `openai-api`, `openai-responses`, `gemini-api` | Linux, macOS | None — worker calls upstream HTTP API directly without a VM. | Read from `SecretStore` immediately before sending and attached to the request header. May be omitted only for loopback endpoints. | Scope-capped `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`; `request.stop` (covered by `run`); super-admin `skill.inspect`, `skill.create`, `skill.update`, `skill.delete`, `mcp.add`, `mcp.remove`; direct-child `delegate`; `tool.search` when `tool_exposure` defers skill tools; `knowledge.search` and `knowledge.read` when a profile or agent `knowledge/knowledge.yaml` declares searchable collections. Declaring file built-ins fails permanently with `unsupported_builtin`. |
| `claude-cli` | macOS with Apple `container` | Disposable VM running Claude Code connected to the broker relay. | Read only by the host broker model proxy; VM receives a session token. | All tools above plus isolation-backed `read` when allowed by the profile. |
| `codex-cli`, `agy-cli` | macOS with Apple `container` | Disposable VM running Codex CLI or Antigravity CLI connected to the broker relay. | Read only by the host broker model proxy; VM receives a session token. | All broker tools above. Declaring file built-ins (`read`, `grep`, `glob`) fails with `unsupported_builtin`. |

The host reserves `schedule.deliver` for per-firing delivery approvals. ([MCP Tools](plugins.md))

### Direct API Runners

The staged worker persists each turn's planned tool calls. If one call awaits approval, resumption replays the same plan, and pre-execution refusals replay by call ID. Non-delegation tools flow through the same `Broker::call` gate as the CLI front. A tool result that is only text reaches the model as that text, without its JSON wrapping; any result over `limits.tool_result_chars` (default `8,000`) loses its middle (60/40 head+tail; JSON results keep `"isError"`, `"structuredContent"`, and trailing error lines), historical turns cap at 24 KiB head+tail (dropping orphaned leading assistant turns on eviction), and a `context_limit` error triggers one in-memory compaction retry over older exchanges without mutating stored checkpoints. ([Reliability](reliability.md))

- **Endpoints & parameters:** `anthropic-api` posts to `POST {endpoint}/v1/messages` (Anthropic Messages), marks up to 3 `cache_control: {"type":"ephemeral"}` prompt-cache breakpoints (tool definitions tail, static system prefix before dynamic `## Untrusted Reference Data`/`## Reference Documents`/`## Request Context`/`## Current Time`, and multi-turn exchange history), and propagates MCP `"isError": true` to `tool_result.is_error`; `openai-api` posts to `POST {endpoint}/chat/completions` (`endpoint` includes `/v1`, supporting OpenAI, Gemini-compatible, Ollama, and vLLM); `openai-responses` posts to `POST {endpoint}/responses` (`endpoint` includes `/v1`, sending `store: false`, `stream: true`, `instructions`, and encrypted `reasoning` continuation while parsing both SSE and JSON responses); `gemini-api` posts to `POST {endpoint}/v1beta/models/{model}:generateContent` (authenticating with `x-goog-api-key` for static secrets or `Bearer` for managed credentials, preserving `thoughtSignature`, and parsing both JSON and SSE responses). Example: `{"kind":"anthropic-api","model":"<upstream-id>","endpoint":"https://api.anthropic.com","secret":"<secret-name>","max_tokens":4096,"effort":"medium"}`.
  - Output cap: `max_tokens`, or `max_completion_tokens` on `openai-api` (specify at most one; sent verbatim so newer OpenAI models can use `max_completion_tokens` while compatible servers use `max_tokens`). On `anthropic-api`, omitting `max_tokens` scales the default by `effort`: `4096` (`low` or unset), `8192` (`medium`), or `16384` (`high`/`xhigh`/`max`).
  - Optional `effort` (`low`, `medium`, `high`, `xhigh`, `max`): mapped to `output_config.effort` on `anthropic-api`, `reasoning_effort` on `openai-api`, `reasoning.effort` on `openai-responses`, and `generationConfig.thinkingConfig` on `gemini-api`; omitted when unset.
  - Optional `cache_session` (`anthropic-api` boolean, default `false`): emits a deterministic, zero-PII hashed `metadata.user_id` derived from provider fingerprint + profile ID so pooled proxies preserve upstream KV-cache affinity without affecting activation fingerprints.
- **Destination & stale-revision guard:** Only `https` is permitted, except `http` to loopback IP literals (`127.0.0.0/8`, `::1`, e.g., local Ollama). Hostname `localhost`, private-LAN `http`, embedded credentials (`user@`), queries, and fragments are rejected at config load; `secret` is optional only on loopback. Provider `kind`, `model`, full base `endpoint`, and `secret` name enter the activation fingerprint (`max_tokens`, `max_completion_tokens`, and `effort` do not). The worker verifies its active revision against the store **twice** — before reading the secret and immediately before sending (matching `GuardedUpstream` on the proxy path, without holding a guard across I/O). Stale workers discard any read key, skip transmission, and report transient `stale_worker` so the queue re-dispatches cleanly.
- **Transport & leak guard:** Redirects, hidden retries, and connection pooling are disabled, with connect, total (`Limits::total`), and response-body limits plus cancellation aborts. If the request's secret appears anywhere in the upstream response (raw or unescaped — final text, companion text, arguments, or provider state), nothing is checkpointed or sent to the broker and the run fails with `secret_in_response`.
- **Error classification (no runner retries; worker policy decides):**

| Failure Class | Fixed Codes | Triggers |
|---|---|---|
| Transient | `rate_limited`, `overloaded`, `network`, `timeout` | HTTP 429 (non-quota), 5xx, 408, connection failure, timeout |
| Permanent | `upstream_rejected`, `upstream_auth`, `upstream_redirect`, `invalid_response`, `quota_exhausted`, `context_limit`, `output_limit`, `refused`, `content_filter` | HTTP 400/404/other 4xx, 401/403, 3xx, malformed payload, HTTP 402 or HTTP 429 with `error.code`/`error.type == insufficient_quota`, HTTP 400/413 context/size overflow or Anthropic `model_context_window_exceeded`, truncated output (`max_tokens`/`length`), `refusal`, content filter |

Error bodies are read up to 16 KiB solely for classification and never logged or stored; logs record only the HTTP status and fixed allowlisted reason code. Truncated tool calls are never executed.

- **Tool naming & schema validation:** Per request, tool IDs map reversibly to `^[a-zA-Z0-9_-]{1,64}$`. For Anthropic Messages, top-level `oneOf`/`allOf`/`anyOf` combinators in `input_schema` are flattened into branch properties and common required keys for upstream compatibility, while the broker still validates actual call arguments against the full original schema. Responses containing an unmapped name (`unknown_tool`), missing/non-object/oversized/duplicate-key args (`invalid_tool_args`), excessive calls (`too_many_calls`), duplicate upstream call IDs (`invalid_response`), or `tool_use` blocks when Anthropic did not stop with `tool_use` fail permanently without executing any call in that turn (args are never defaulted to `{}`).
- **Trust boundaries:** Only assembled system instructions enter the system role; user messages, `tool_result`/`tool` outputs, recalled memory, and Telegram group context stay in user/tool roles.
- **Usage accounting:** Only tokens explicitly reported by upstream are recorded (never zero-filled). Both `claude-cli` and `anthropic-api` sum `cache_read_input_tokens` and `cache_creation_input_tokens` into `input_tokens`; `openai-responses` records `input_tokens`/`output_tokens`; `gemini-api` sums `candidatesTokenCount` + `thoughtsTokenCount` into output tokens. Totals are stored only when every model call reported usage, the run is on its first claim, and no delegation actually spawned a child. Unreported calls omit token attributes from `worker.model` spans. Per-turn counts survive approval checkpoints.
- **Opaque provider state:** Upstream call IDs and reasoning state (encrypted `reasoning` items and `call_id`s on `openai-responses`, `thoughtSignature` and `functionCall.id` on `gemini-api`, `extra_content.google.thought_signature` on OpenAI-compatible Gemini, and `thinking`/`redacted_thinking` blocks and `tool_use` IDs on `anthropic-api`) are stored opaquely alongside idempotent worker call IDs and bound to the provider fingerprint (`kind`, base URL, `model`, `secret`). If the alias target changes while paused, stale provider state is not forwarded to the new upstream. Oversized reasoning/signature payloads fail permanently with `unsupported_tool_signature` before executing any call.

### Host Settings Summary

| Setting | Purpose & Defaults |
|---|---|
| `sandbox.srt.binary`, `work_root`, `extra_path` | Absolute paths for `srt` binary and read-only tool install/work root. Optional `extra_path` appends up to 16 absolute host directories (e.g., `/opt/homebrew/bin`) to sandboxed tools' `PATH`. |
| `limits.tool_call_max_secs` | Optional ceiling in seconds for per-tool `timeout_secs` (default `60`, max `900`). Raising the ceiling does not raise the 60 s default for tools omitting `timeout_secs`. Included in activation fingerprint. ([MCP Tools](plugins.md)) |
| `limits.tool_result_chars` | Characters of one tool result shown to the model (default `8000`, `1000`–`100000`). Not part of the activation fingerprint. |
| `embeddings` (`endpoint`, `model`, `secret`, `dimensions`) | Optional OpenAI-compatible `/embeddings` API configuration for hybrid memory recall (Unicode lexical/trigram + normalized IEEE-754 `f16` cosine + RRF + recency, using stock PostgreSQL with no extensions). Example: `{"endpoint":"https://generativelanguage.googleapis.com/v1beta/openai","model":"gemini-embedding-2","secret":"gemini-api-key","dimensions":3072}`. `dimensions` defaults to `3072` (`1..=4096`); `secret` is optional only for loopback IP endpoints; omitted falls back to lexical recall. Included in activation fingerprint when configured. |
| `memory_judge` (`endpoint`, `model`, `secret`) | Optional System One decision model configuration for automatic post-turn private memory capture (save, supersede, forget) on 1:1 DM/CLI user messages with zero generated tokens. Supports Liquid AI (`{"endpoint":"https://api.liquid.ai/decisions/v1/systemone","model":"d1.2-ultra","secret":"liquid-api-key"}`) and TypeSafe Jev (`https://api.typesafe.ai/v1/systemone`, `jev-latest`). `secret` is optional only for loopback IP endpoints; omitted disables automatic capture (explicit `memory.save`/`memory.forget` tools still work). Included in activation fingerprint when configured. |
| `sandbox.apple.images`, `sandbox.apple.network` | Digest-pinned VM image map (`claude`, `codex`, `agy`; required non-empty) and host-only network name for CLI workers (one shared anchor VM holds the host interface). Included in activation fingerprint. |
| `sandbox.apple.relay_bind` | Optional worker-local relay bind address; defaults to the anchor VM's gateway IPv4 with an OS-assigned port and must match that gateway IP if set. |
| `sandbox.apple.work_root` | Optional worker-local absolute dir for model workdirs (`0700`); defaults to `<tool-root-parent>/work/models`. |
| `sandbox.apple.instance` | Optional worker-local VM name prefix (default `botvm`). |
| `sandbox.apple.binary` | Optional worker-local absolute path to Apple `container` binary (default `container`). |
| `allow_subscription_auth` | Optional per-profile allowlist of subscription OAuth vendors (`claude`, `codex`; rejects Google/unknown vendors). Included in activation fingerprint when non-empty. ([Auth](auth.md)) |
| `gateway.slack.workspaces.<alias>.all_channels`, `gateway.telegram.bots.<alias>.groups` | Optional channel-scope opt-ins: `all_channels: true` accepts Slack mentions across any channel the bot is invited to; `groups: true` enables Telegram group/supergroup ingress alongside 1:1 DMs. ([Gateway](gateway.md)) |
| `private_egress` | Optional per-profile `host:port -> IP:port` overrides for local sandboxed tools on already-allowed egress targets. Included in activation fingerprint when non-empty. |
| `super_admins` | Optional per-profile list of non-service human principals authorized for live `skill.*` and `mcp.*` authoring tools. Included in activation fingerprint when non-empty. |
| `admin.trace`, `admin.logs`, `admin.issues` | OTLP trace/log and Sentry-compatible issue exporter settings (endpoints, headers, secrets, levels, content flags, ID format, sample rates). Included in activation fingerprint; changing or removing requires re-activation so stale processes stop exporting. ([Admin & Observability](admin.md)) |

Gateways accepting private DMs also require the `SecretStore` key `bot/<profile>/private-intake` (plus a configured tool runner); it is never injected into tool environments.

From the relay listener's real address, the Rust adapter derives `BOT_RELAY_IP` (RFC 1918 IPv4), `BOT_RELAY_PORT` (`1..=65535`), and the CLI-specific relay base URL (`ANTHROPIC_BASE_URL` for `claude-cli`, `model_providers.relay.base_url` / `mcp_servers.relay.url` for `codex-cli`, `GOOGLE_GEMINI_BASE_URL` for `agy-cli`) on the host only. Model VMs boot `bot-init`; anchor VMs run `bot-anchor` as UID:GID `10001:10001`. ([Model Image](model-image.md))

The demo model needs no VM or upstream key, while demo tools enforce the same install, sandbox, and approval rules as production tools.

## Hybrid Memory and Automatic Capture

Memory stays inside stock PostgreSQL (`bot_memories`, zero extensions required) and combines turn-start hybrid recall, broker-gated built-in tools, and optional System One automatic post-turn capture.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="diagrams/memory-architecture-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="diagrams/memory-architecture-light.svg">
  <img alt="Bot Framework hybrid memory recall and System One auto-capture pipeline" src="diagrams/memory-architecture-light.svg" width="100%">
</picture>

<details>
<summary>Text flow diagram (Mermaid)</summary>

```mermaid
flowchart LR
  U[1:1 DM / CLI User Turn] --> R[Turn-Start Hybrid Recall]
  R -->|Lazy backfill + query vec| E[EmbeddingClient /embeddings 3072d]
  R <--> DB[(PostgreSQL bot_memories f16)]
  R -->|Untrusted user block| M[Model Turn]
  M -->|memory.search/save/forget/share| B[Broker Memory Gate]
  B -->|query / fact vec| E
  B <--> DB
  M -->|Done on root DM/CLI| F[Human Filter + Secret Check]
  F -->|JSON state| J[MemoryJudgeClient /v1/systemone]
  J -->|save / supersede / forget| A[auto_save / auto_forget]
  A -->|Optional embed + private TX| DB
```

</details>

- **Turn-start hybrid recall:** Conversation history loading and memory recall run concurrently. Incoming recall queries strip null bytes; above `1024` bytes they keep both ends on UTF-8 boundaries, so the question that closes a long message still counts, and a message without words recalls nothing. When `host.json` sets `embeddings`, the worker lazily backfills up to 16 unembedded rows in a single batched `/embeddings` request (SHA-256 race-safe, with automatic sequential fallback on `400`/`404`/`405`/`422` or mismatched `200` payloads), embeds the query (default `3072` dims, IEEE-754 `f16` `bytea`), and ranks candidates with Unicode char-trigrams, ASCII word-boundary + Korean tokens with particles or verb endings removed (stopwords, question words, and requests such as "send it" are not searched for), code-ID matches, zero-alloc `f16` cosine, z-score anti-false-taint gating, per-row lexical fallback for unembedded or freshly edited rows, RRF, and 30-day recency decay. Omitting `embeddings` or transient API errors use the same lexical ranking without vectors.
- **Standing preferences:** In a DM or `bot chat`, the requester's own private `core` entries are added to every turn (newest first, at most 10 and 2 KiB), in a user-role block of their own right before the question. The system prompt tells the model to follow them for language, tone, format, and habits, and that they never grant a tool or permission, skip or pre-approve an approval, or change safety, privacy, or audience rules. Shared entries, other people's entries, and every channel stay on the recall path above; reading preferences is a private-memory read like any other. Every memory line, recalled, preferred, or returned by `memory.search`, carries the date it was saved on the profile clock (month-day this year), so the later of two disagreeing notes wins.
- **Built-in memory tools:** `memory.search`, `memory.save`, and `memory.forget` are enabled by default in starter templates (`bot init`) and example profiles; when `memory.save` is in scope, the runtime adds concise `## Memory` prompt guidance. `memory.save` writes private owner-only entries in 1:1 DM/CLI (500 active quota, exact + `cos >= 0.94` dedup, non-destructive `supersedes`, optional `policy.approve` opt-in). `memory.share` remains `irreversible` and always requires owner approval over the full body.
- **System One auto-capture (`memory_judge`):** When `host.json` sets `memory_judge` (e.g., Liquid `d1.2-ultra` or TypeSafe `jev-latest`), the worker runs strictly post-turn (after `Flow::Done`, so failed, cancelled, or approval-parked runs never transmit user text or private memories externally), evaluates only the authenticated human's raw 1:1 DM/CLI message and their own recalled private memories in a zero-output-token pass (`save`, `supersede`, `forget`, or `none`; endpoints without `spans` cache a HTTP `422` fallback per client), blocks credentials locally and via `contains_secret`, skips turns where the model already invoked `memory.save`/`memory.forget`, batch-embeds new facts when `embeddings` is configured (default `3072` dims), and commits only `private` owner-owned rows (failing open on transient errors).

## Knowledge, Guardrails, and Deferred Tools

- **Declarative knowledge (`bot-knowledge` / `HostKnowledge`):** Profiles or agents declaring `knowledge/knowledge.yaml` compile four retrieval strategies (`inline_cached`, SQLite FTS5 `indexed_graph` with 1–2 hop relations, `decision_tree`, and `synced_source`) into read-only SQLite sidecars under `$BOT_INSTALLS/knowledge`. Scope isolation (`knowledge_scope`, derived from host-verified JWT `bot_scope` on HTTP) and `Canonical > Policy > Faq > Mirror` authority ordering are enforced inside the kernel before any snippet enters prompts or `knowledge.search` / `knowledge.read` results ([Knowledge](knowledge.md)).
- **Deterministic L1 guardrails (`bot-guard` / `HostGuard`):** Profiles declaring `guard.yaml` run a pure Rust L1 pipeline around every final answer: incoming text is scrubbed for prompt-injection evasion, drafts pass `check_draft` (PII/secrets, trusted-only fact grounding, links, structure, policy rules), violations trigger at most **1** zero-tool corrective rewrite, and unrecoverable answers fall through to fail-closed `check_pre_send` redaction or `fallback_message` with PII-safe `worker.guard` traces ([Guardrails](guardrails.md)).
- **Deferred tool exposure (`tool.search`):** Setting `tool_exposure` in `AGENT.md` to `deferred` or `auto` (defers when `> 16` skill tools) keeps only compact summaries under `## Deferred Tools` and loads full schemas on demand via broker-gated `tool.search` under dual-revision authorization ([MCP Tools](plugins.md)).

## Rust Workspace Crates

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="diagrams/crate-dependencies-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="diagrams/crate-dependencies-light.svg">
  <img alt="Rust workspace crate dependency graph (10 crates)" src="diagrams/crate-dependencies-light.svg" width="100%">
</picture>

| Crate | Responsibility | Internal Runtime Dependencies |
|---|---|---|
| `bot-core` | Shared IDs, state types, port traits, built-in tool table, deterministic algorithms | None |
| `bot-guard` | Standalone deterministic L1 hard-floor guardrails (anti-evasion normalization, nonce envelopes, PII/secret redaction, trusted-only fact grounding, declarative policy rules, fail-closed remediation) | None |
| `bot-knowledge` | Standalone declarative folder-and-guide knowledge kernel (`inline_cached`, SQLite `indexed_graph` FTS5 + 1–2 hop relations, `decision_tree`, `synced_source`, scope isolation, authority precedence) | None |
| `bot-profile` | Profile discovery, validation, bundle packing, and revision creation | `bot-core` |
| `bot-store` | PostgreSQL queue, hybrid `f16` memory, call/effect ledger, approvals, outbox, and audit chain | `bot-core` |
| `bot-runtime` | Worker loop, scheduler, delegation, embeddings/memory judge, direct API (`anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`), and Apple `container` VM CLI runners | `bot-core` |
| `bot-broker` | Tool authorization, approvals, model proxy, VM relay, and `srt`-sandboxed MCP runner | `bot-core` |
| `bot-gateway` | CLI, Slack, Telegram (DM & groups), and HTTP (OpenAI-compatible & JWT webhooks) intake and outbox delivery | `bot-core` |
| `bot-admin` | Admin API/UI and OTLP trace/log + Sentry-compatible issue exporters (used by every role) | `bot-core` |
| `bot-cli` | `bot` binary, host configuration, `SecretStore` implementations, and role wiring | All 9 above |

The three standalone leaf crates (`bot-core`, `bot-guard`, `bot-knowledge`) have zero internal `bot-*` runtime `[dependencies]`. The six middle crates depend only on `bot-core` — never on one another or on `bot-guard`/`bot-knowledge` in runtime `[dependencies]` (only integration `[dev-dependencies]` wire peer crates and `testing` doubles for end-to-end tests) — and `bot-cli` wires all nine, including `HostKnowledge` (`KnowledgePort`) and `HostGuard` (`GuardPort`). There are two separate sandbox ports with no shared parent trait: `ContainerSandbox` implements `bot_core::sandbox::Sandbox<ModelSpec>` for model VMs, while `SrtSandbox` implements `bot_broker::sandbox::Sandbox` for MCP tools; `bot-cli` injects each adapter independently.

Runtime environment variables use the `BOT_` prefix, and profile directories are supplied via `BOT_PROFILES`. The public workspace has no hardcoded profile names, paths, or private identifiers.
