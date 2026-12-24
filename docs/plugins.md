# MCP Tool Plugins and Built-In Tools

English | [한국어](ko/plugins.md)

Operators register tool servers in `host.json` (`BOT_HOST_CONFIG`) and profiles reference them only by server alias in `tools.yaml`. Servers are language-agnostic MCP implementations (`initialize`, `tools/list`, `tools/call`) requiring no framework library. See [first-tool.md](first-tool.md) for a minimal walkthrough and [profile-spec.md](profile-spec.md) for profile schema rules.

## Local Tool Servers (MCP stdio)

Declare local servers under `servers` in `host.json`:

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

- `root` is an absolute code-only directory; `command[0]` is a relative executable regular file inside `root`; remaining entries are passed without shell expansion. Symlinks and special files are rejected. Keep secrets and runtime data outside `root`.
- **Content-addressed installs:** At startup, the host copies `root` into a read-only installation and computes a deterministic SHA-256 revision from file contents, relative paths, executable bits, directories, and `command` ([`crates/bot-core/src/install.rs`](../crates/bot-core/src/install.rs)). Approval cards and broker execution pin this revision—changing code invalidates prior cards. Local stdio servers always execute in a fresh ephemeral scratch directory per call. Split deployments must deploy identical packages to decision and execution hosts.
- **Private egress (`private_egress`):** For local tools calling private-network services, operators pin per-profile destinations in `host.json`, e.g. `{"private_egress":{"personal":{"calendar.internal:443":"10.0.0.8:443"}}}`. After verifying tool `egress` ∩ profile cap, the sandbox proxy connects only to the pinned IP and port.

## Remote Tool Servers (Streamable HTTP)

Connect already-running MCP servers over Streamable HTTP without installing local files:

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

- **URL & HTTP rules:** `https` required; `http` is allowed only for canonical IPv4 loopback literals (`127.0.0.0/8`). Rejects IPv6 literals (including `[::1]`), `user:pass@`, `#` fragments, invalid ports, and non-canonical numeric IPv4 forms (`0x7f000001`, `2130706433`, `0177.0.0.1`, `127.1`, trailing dots). No redirects, no hidden retries, bounded response size and timeout.
- **Auth (`auth`):** Optional. Either static `{"kind": "bearer", "secret": "<name>"}` (resolved from the calling profile's `SecretStore`) or managed OAuth `{"kind": "oauth", "credential": "<name>"}` (resolved from host-encrypted `bot_credentials` with PKCE login via `bot auth login --profile <p> --server <alias>` and single forced refresh on pre-send `401` + `WWW-Authenticate` — never retrying after `tools/call` has been sent; see [auth.md](auth.md)). Tokens go in the `Authorization` header only and are never logged or audited. Any server response containing the credential value anywhere (raw body, decoded text, keys, numeric encoding, `nextCursor`, session ID, or bounded 64 KiB prefixes of oversized non-2xx error bodies) is rejected (`response_credential` on discovery/list, `result_credential` on tool call). Missing credentials block the call.
- **Egress & DNS pinning:** Exact `url` `host:port` must appear in tool `egress` ∩ profile cap. Every connection validates all DNS answers (rejecting if *any* IP is private, loopback, or link-local without loosening via global private-network settings) and fails over across the vetted public IPs directly. Before every outbound step (`server/discover`, `tools/list`, legacy `initialize`, `tools/call`, session teardown), the broker re-verifies the process's active revision and aborts unsent if stale or unreadable.
- **Protocol negotiation:** Supports MCP `2026-07-28` (probed via read-only `server/discover`; repeats `x-mcp-header` arguments as `Mcp-Param-*` headers) and legacy `2025-11-25`, `2025-06-18`, `2025-03-26` (uses `initialize` -> `initialized` and session ID; sends `MCP-Protocol-Version` from `2025-06-18` onward). Never uses write `tools/call` for version probing or retries.
- **Constraints & failure semantics:** Remote tools cannot declare `effects: true`, `secrets`, or `env` (rejected at activation); outbound `_meta` carries only `bot/call-id`, `bot/profile-id`, and `bot/run-id` (never `bot/principal`, `bot/trigger`, `bot/conversation`, or `bot/destination`). Only `2xx` responses with matching JSON-RPC request IDs are authoritative; disconnects, timeouts, and non-`2xx` responses (including `401`/`403`/`5xx`) leave execution unknown (writes hold, reads retry transiently). Install revision binds `url`, `transport`, and bearer secret name.

### Tool Definition Locking (`tools.lock.yaml`)

When a server exposes a non-kebab tool name (e.g. `get_forecast`), set `name` on the `tools.yaml` entry (`[A-Za-z0-9_.-]+`, <= 128 chars; defaults to `id`). Models, scopes, and approvals use `skill.id`; MCP `tools/list`, `tools/call`, and `Mcp-Name` use `name`. Lock mismatches fail with `lock-name-mismatch`.

When `input` is omitted in `tools.yaml`, the loader reads the input schema and description from sibling `tools.lock.yaml` (fallback order for model-visible description: lock description -> schema `description` -> tool ID, max 4 KiB UTF-8; inline `input` ignores the lock; omitting both fails with `missing-input`). Review synced `description` text for prompt-injection instructions before deploying.

```sh
bot mcp sync <skill-dir-under-BOT_PROFILES>
```

- Validates directory structure, symlink absence, `profile.yaml` (`id == folder`), and target `SKILL.md` (front matter, name match, single-file 64 KiB cap) using the same loader as `bot validate`, reading credentials only from that profile's secret store.
- Fetches all `tools/list` pages (up to 16 pages / 4,096 tools; rejects invalid/repeating `nextCursor` or mid-fetch `list_changed`), filters to tools declared in `tools.yaml` (failing on missing or duplicate server names), scans the entire response for leaked credentials before accepting, validates input schemas against the profile vocabulary, and writes deterministic `{id, name, description, input_schema, sha256}` entries where `sha256` is the RFC 8785 canonical JSON digest of `{"name","description","inputSchema"}`.
- Supports both remote (`transport: "http"`, with optional static bearer or OAuth) and local (`stdio`) servers. Local stdio sync runs the server inside `srt` from a read-only install with zero network egress, zero secrets, and only declared non-secret `env.yaml` entries, terminating and reaping the process group afterward. Run `bot validate` afterward to verify full profile references and per-agent 64 KiB skill sums.
- At execution time, the broker compares the server's live tool definition digest against the lock before calling (`tool_definition_changed`, `tool_missing`) for both HTTP and stdio servers.

## Tool Declarations and Standard Call Flow

Each tool in `tools.yaml` requires `id`, `class` (`read`, `write`, `irreversible`), and `scopes` (>= 1), plus optional `name`, `external`, `effects`, `env`, `secrets`, `egress`, `timeout_secs`, `destination`, and `input`.

1. **Authorize & approve:** Broker pins tool name, revision, and arguments; checks scopes, risk class, and rate limits; blocks until any required human approval completes.
2. **Isolate:** Starts a fresh sandbox per call from an empty environment containing only declared `secrets` and `env` keys (verifying `env` names and values match both pinned and current revisions), plus host-injected proxy and callback URLs.
3. **Invoke:** Verifies negotiated MCP version and tool schema, then sends `tools/call` with host-owned `params._meta`, e.g. `{"bot/call-id":"c-17","bot/conversation":{"id":"owner","kind":"cli","thread":null},"bot/generation":4,"bot/principal":"local:owner","bot/profile-id":"personal","bot/run-id":"r-3","bot/trigger":"message"}` (plus `bot/destination` for `destination: "reply"` tools). `stdout` is MCP; `stderr` is bounded and redacted; no parent FDs are inherited.
4. **Record & terminate:** Persists the result by logical call ID and terminates the process. Downstream idempotency keys hash `[profile, run, call(, step)]` (excluding `generation` and claim). Unknown outcomes without safe read verification hold the call. An answer that is not a readable JSON-RPC frame (malformed, or over 1 MiB; a local server's line may also carry the pictures of one call) is a tool error the model sees when the tool is `read`, and holds the call otherwise.

- **Identity, origin, & conversation:** `bot/principal` preserves the authenticated requester (`local:<account>`, `slack:<ws>/<user>`, `telegram:<user-id>`, `http:<endpoint>/<sub>`, `service:<name>`) across delegation, approvals, and resumes; models cannot spoof `_meta`. `bot/trigger` records root origin: `message` (CLI/Slack/Telegram human input including private DM), `http`, `schedule` (static cron or user schedule), `wake`, or `unknown`. Interactive tools waiting for user replies should accept only `message`. `bot/conversation` carries the host-verified read-only conversation (`{"id","kind","thread"}`) for every local stdio tool (including `read` tools), separate from `bot/destination` which stays gated on `destination: "reply"` mutating tools.
- **Timeouts & limits:** Default timeout is `60s`; `timeout_secs` allows `1..=900` up to host `limits.tool_call_max_secs` (default `60`, max `900`; exceeding fails activation with `tool-timeout-over-cap` or blocks pre-call with `tool_timeout_over_cap`). Sandbox deadline is `max(300s, timeout + 240s)`; proxy tunnel deadline is `600s` (raised to match when `timeout_secs > 600`); VM CLI loop idle/total budgets stretch above defaults (`max(idle, timeout + 60s)` and `max(total, timeout + 300s)`) when an agent declares `timeout_secs > 60`, and `/mcp` `tools/call` streams SSE `: keepalive` comments every 15s when the client accepts `text/event-stream`. Callback frames are capped at 64 KiB. Post-send `timeout` is unknown (writes hold without auto-retry; see [reliability.md](reliability.md)).
- **Input schema vocabulary:** Supported keywords: `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`, `minItems`, `maxItems`, `minLength`, `maxLength`, `minimum`, `maximum`, `pattern`, `anyOf`, `oneOf`, `allOf`, `title`, `description`, `default`, plus non-validating annotations (`$schema`, `$comment`, `examples`, `format`, `deprecated`, `readOnly`, `writeOnly`). Local `$defs`/`definitions` and `#/$defs/<name>`/`#/definitions/<name>` `$ref`s are expanded at compile time (percent-decoded, then JSON Pointer `~1`/`~0`); `$ref` siblings may be annotation keywords only; recursive/external/missing refs or > 20,000 expanded nodes are rejected. `pattern` uses portable Rust regex syntax without `\d`/`\w`/`\s`/`\b`, inline flags, or lookaround.
- **External & destination declarations:** Set `external: true` (default `false`) on any tool that sends input to third parties (including search); calling an `external` tool after recalling private memory escalates approval. `destination: "reply"` injects the original conversation into `_meta["bot/destination"]`. `destination: {recipient: "args.<path>", content: "args.<path>"}` targets an argument-specified recipient and automatically elevates the tool's effective class to `irreversible`.

## Pictures for the Person

A local stdio tool can hand the person pictures (a screenshot, a chart) with the bot's answer. The model never receives the bytes.

```json
{"type":"image","data":"<base64>","mimeType":"image/png","annotations":{"audience":["user"]}}
```

| Rule | Behavior |
|---|---|
| Who gets it | Only items whose `annotations.audience` includes `user`; any other image is refused (`result_shape`), and remote HTTP servers stay text only |
| Formats | JPEG, PNG, WebP, GIF; the leading bytes must match `mimeType` |
| Size | ≤ 700 KiB each, decoded |
| Count | ≤ 4 per call; ≤ 8 per root run, delegated children included |
| `isError: true` | Pictures are dropped |

- A picture that breaks a limit is left out and one line tells the model why; the text result still counts and the call is not held. Text keeps its own budget, and a local server's line may be 1 MiB plus four full pictures.
- A line longer than that (about 4.6 MiB: one 4 MB picture, or six of 700 KiB) fails the whole call as an unreadable answer: its text is lost too, a `read` tool returns an error, and any other call is held.
- In the result the model reads one line per picture, such as `[picture 1 goes to the person with your reply]`. Where the answer cannot carry pictures (CLI, HTTP, a static cron run, another destination) the line is `[picture 1 stays behind: only chat replies carry pictures]`.
- A declared credential value inside the picture bytes blocks the whole result (`result_credential`).
- How pictures are kept and sent: [reliability.md](reliability.md#pictures-from-tools) and [gateway.md](gateway.md#pictures-from-tools).

## Optional Callbacks for Multi-Step Writes

Tools performing multiple external writes declare `effects: true` to record step progress against `BOT_EFFECT_URL` (`http://bot-effects.invalid/effect`, handled locally by the per-call proxy with no extra `egress` entry; NDJSON over bidirectional FD where supported). Approval still happens once at the call boundary.

```jsonl
{"v":1,"id":"0","method":"effect.status","step":"upload","args":{"file":"summary","target":"inbox"}}
{"v":1,"id":"0","state":"none","send":false}
{"v":1,"id":"1","method":"effect.request","step":"upload","args":{"file":"summary","target":"inbox"}}
{"v":1,"id":"1","state":"started","effect":"e-17","send":true}
{"v":1,"id":"2","method":"effect.status","effect":"e-17","outcome":"confirmed","receipt":"file-17"}
{"v":1,"id":"2","state":"confirmed","receipt":"file-17","send":false}
```

- **`effect.request`:** Binds the argument digest to `(call_id, step)`. Returns `send:true` only when claiming a new step or consuming an operator `not_executed` verdict atomically. Mismatched args for an existing step return `conflict`.
- **Pre-approved calls:** Static cron tools with `preapproved` ([profile-spec.md](profile-spec.md#pre-approved-static-calls-and-designated-human-approval)) must send `args: {"operation":"...","target":"...","params":{...}}` for every write. New `send:true` grants require an exact allowed `(operation, target)` match and consume 1 UTC daily quota (`denied` for out-of-scope/quota/paused; `stale` for revoked/replaced/old-pause-generation; `invalid` for bad shape; `conflict` on valid-grant args mismatch).
- **`effect.status`:** Querying with `{step, args}` never claims a step (`none`, `started`, `held`, `rejected`, or `confirmed` with `receipt`; always `send:false`). Querying/reporting by `effect` + `outcome` (`confirmed`/`rejected`/`held`) records final step status; mixing step lookup with `effect`/`outcome` returns `invalid`. On `unavailable`, retry status lookup without writing.
- **Credential scrubbing:** Receipts, hold reasons, and step names are scanned before persistence. Credential leaks in a step name return `invalid`; leaks in receipts or hold reasons hold the step with `receipt_credential` or `reason_credential` without persisting the raw text.
- **Recovery after operator `not_executed` verdict:** Status returns `resolution: "not_executed"` (tools cannot send `resolution`):

```json
{"v":1,"id":"7","state":"held","effect":"e-17","resolution":"not_executed","send":false}
```

1. Call `effect.status{step, args}`. Reuse `receipt` on `confirmed`, exit on `rejected`, and verify externally without writing on `started` or unresolved `held`.
2. On `none` or `resolution: "not_executed"`, perform a read-only check at the downstream system (crashing here does not consume the verdict).
3. If the write is still needed, call `effect.request{step, args}` and write **only if `send:true`**, then report the outcome.

## Built-In Tools Exposed to Models

All 23 framework-reserved tool IDs (`delegate`, `tool.search`, `knowledge.search`, `knowledge.read`, `math.eval`, `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`, `schedule.deliver`, `request.stop`, `skill.inspect`, `skill.create`, `skill.update`, `skill.delete`, `mcp.add`, `mcp.remove`, `access.list`, `access.grant`, `access.revoke`) cannot be declared in `tools.yaml`.

- `anthropic-api`, `openai-api`, `openai-responses`, `gemini-api`, and VM CLI runners expose `memory.share`, `memory.search`, `memory.save`, `memory.forget`, `schedule.create`, `schedule.list`, `schedule.cancel`, and `math.eval` when within the agent's scope cap, plus `request.stop` (which `run` covers) and `delegate` (`{"agent":"main/research","instruction":"Summarize today's agenda"}`) for agents with direct children, `tool.search` when deferred tool discovery (`tool_exposure: deferred` or `auto` with >16 skill tools) is active, and `knowledge.search`/`knowledge.read` when a profile or agent `knowledge/knowledge.yaml` configures searchable collections (`indexed_graph`, `decision_tree`, or `synced_source`). The host uses `schedule.deliver` internally for delivery-draft approval. A [brief agent](profile-spec.md#brief-agents) is offered only `delegate`, `tool.search`, `knowledge.*` and `math.eval` of these; calls to the others are refused.

| Discovery / Knowledge Tool | Class | Parameters | Behavior |
|---|---|---|---|
| `tool.search` | `read` | `query` (1–512 chars), optional `limit` (`1..=20`, default `8`) | Searches deferred skill tools authorized under **both** pinned and current revisions (never exposing unauthorized tools or secrets); matched tool schemas activate deterministically on the next turn. |
| `knowledge.search` | `read` | `query` (1–1024 chars), optional `kind`, `category`, `as_of_date` (`YYYY-MM-DD`), `limit` (`1..=20`, default `8`) | Queries host-scoped profile/agent collections with bi-temporal validity, authority precedence, 1–2 hop governing relations, and 1,000-char snippet truncation markers ([Declarative Knowledge](knowledge.md)). Scope is host-derived (`BOT_KNOWLEDGE_SCOPE` or signed JWT `bot_scope`), never model-supplied. |
| `knowledge.read` | `read` | `doc_id` (ID, SKU, or alias, 1–256 chars), optional `collection`, `as_of_date` (`YYYY-MM-DD`) | Reads one full document plus governing overrides and related references under the same host-derived scope and bi-temporal rules. |
| `math.eval` | `read` | `expression` (1–256 chars), optional `round` (`none`, `floor`, `ceil`, `round`) | Evaluates deterministic scaled-decimal arithmetic (`+`, `-`, `*`, `/`, parentheses, postfix `%`) in-process and feeds the verified result into L1 `TrustedCorpus` grounding. |
- For profile `super_admins` holding the matching scopes, the 6 live-management tools below are also exposed (hidden from non-super-admins; direct calls fail with `not_super_admin`). VM CLI runners (`claude-cli`, `codex-cli`, `agy-cli`) expose dot names as underscores (`memory_share`, `skill_create`); API runners map aliases per request.

| Super-admin tool | Class | Behavior |
|---|---|---|
| `skill.inspect` | `read` | Inspect agent tree, descriptions, skill byte budget (64 KiB cap), skills (or one skill body), MCP servers, secret backend, and secret **names** (never values). |
| `skill.create` | `write` | Create a profile-wide or agent-scoped `SKILL.md`, validate, and activate live. |
| `skill.update` | `write` | Update an existing skill's `description` or body (preserving `tools.yaml`/`tools.lock.yaml`), validate, and activate live. |
| `skill.delete` | `write` | Remove a skill folder and prune unused tool scopes, validate, and activate live. |
| `mcp.add` | `write` (`external`) | Register a remote Streamable HTTP (`tools/list` auto-locked) or local stdio MCP server, store secrets encrypted, validate, and activate live. |
| `mcp.remove` | `write` | Remove an MCP server, its skill tool bindings, and unused scopes (`remove_secrets: true` also deletes unused encrypted secrets), validate, and activate live. |

- Management mutations are atomic: any validation, install, or DB failure rolls back disk edits. Success commits the new bundle and active revision while preserving existing `bot_grants`, then hot-reloads the in-process registry, runners, sandboxes, and decision gate with no restart.
- Secret values (`secret_value`, `secret_values`) are registered with `Redactor`, stored encrypted in SOPS (`sops set`) or keychain (`bot/<profile>/<name>`) with immediate cache flush, and never written to plaintext files or approval cards. Under `BOT_SECRETS=env`, runtime secret writes are rejected (`secret_store_failed`): pre-set `BOT_SECRET__<PROFILE>__<NAME>` and omit `secret_value`/`secret_values`, or use `sops:<file>` / `keychain`.
- The broker checks pinned and current permissions on every built-in call. `memory.share` requires the owner to approve the exact body from their DM or `bot chat`. `memory.search` runs hybrid (embedding + lexical) recall under the same visibility and `private_memory_read` taint rules as turn-start recall; without `query` (or with a blank one) it lists visible entries newest first, up to 50, adding `more` when older ones exist. `memory.save` (private, 1:1 DM/CLI only, 500 active entries per owner, automatic exact/near-duplicate skipping, optional `kind: "core"|"fact"` and non-destructive `supersedes` on owner-owned private entries) requires owner approval only when `policy.approve` lists `memory.save` (computing embeddings only after approval passes); when `memory.save` is in scope, the runtime injects concise `## Memory` guidance so models save durable facts proactively, its result also lists up to three similar private notes (`similar`: ID, saved date, first 120 characters, ranked like `memory.search`) so a stale one can be forgotten or superseded, and `host.json` `memory_judge` can additionally automate save/supersede/forget decisions on 1:1 DM/CLI user turns. `memory.forget` soft-deletes one owner-visible memory in 1:1 DM/CLI (wiping body and embedding columns of every version of it, and requiring owner approval when `policy.approve` lists `memory.forget`). Confirmed rejections replay deterministically by call ID ([reliability.md](reliability.md)).

### Access Tools

For a profile with [`features`](profile-spec.md#features-access-changed-from-chat), super admins holding the matching scopes (`access.list`, `access.grant`, `access.revoke`) also get:

| Tool | Class | Behavior |
|---|---|---|
| `access.list` | `read` | Features, people with roles, origin, and level per feature, and recent knocks (people turned away for not being members). Only in a DM or the terminal. |
| `access.grant` | `irreversible` | `{person, name?, role?, features?: {<id>: "read"\|"write"}}`. `person` is a principal, a name on record (a database row or `members[].name`), or the name they last knocked with ([Unclear names](#access-tools)). A new person needs `role` unless only one role is not held by super admins. |
| `access.revoke` | `write` | `{person, features?: {<id>: "none"\|"read"}}`. Only lowers, at once, without a card unless `policy.approve` lists it. Without `features`, an added person is removed and a profile person blocked. |

- **Approval:** the grant card shows the principal, name, role, and every feature whose standing changes, including changes nobody asked for (a role change, or a level left from before), and on a role change the levels that stay above the new role (`Kept`). The result handed back to the model names no base role. If the change would now be worked out differently, at the click or at execution, a new card is asked for.
- **Who may:** only in runs a person started with a message, never schedules, wakes, webhooks, or API requests. Super admins cannot be targets, and service or API principals are not people.
- **Unclear names** change nothing; in a DM or the terminal the answer lists candidates with their principals. Naming the account (`telegram:<id>`, `slack:<workspace>/U…`) is always surer than a name. A name is unclear when:
  - two people have it, or a super admin has it too;
  - it is only digits or text with `:` that is not a principal, or shaped like a Slack user ID and not a name `profile.yaml` gives;
  - a grant finds it only in a knock and a profile member of the same surface (`telegram`, `slack:<workspace>`) has no name on record;
  - a revoke finds it only as a name from chat (a knock or a database row) and another profile member shares the surface.

### Schedules and Follow-Up Wakes

- **Chat schedules:** `schedule.create` takes `instruction`, either `at` (UTC RFC 3339, up to 1,830 days ahead) or `cron` (5-field + optional IANA `timezone`), optional `quiet` (default `false`; quiet runs returning `<quiet>` suppress replies), and optional `destination: {binding, conversation: {kind, id, thread?}}`. `schedule.list` lists the caller's active schedules, each with its timing, `next` run on the profile clock, and the first 120 characters of its instruction (`task`); the instruction is replaced by `"elsewhere": true` unless the caller is in a DM, `bot chat`, or the conversation that created it, and showing one written after a private read marks the run as private-tainted. `schedule.create` also returns `with_same_time`, up to three of the caller's active schedules due in the same minute (or sharing the cron expression and timezone), under the same rule; a private-derived instruction is left out there unless the run already read private memory. `schedule.cancel` cancels by `{"id":"<schedule-id>"}`.
- **Stopping earlier requests:** `request.stop` (no arguments, no scope of its own: `run` covers it) cancels the requester's unfinished requests in the same conversation that were asked before the current one (queued, running, or waiting for an approval, whose card then runs nothing), as an operator cancel does. A DM counts as one conversation whatever thread a message is in. In a channel the thread comes first, and the whole channel when none of theirs is in it; terminal and API threads stay separate. It returns `stopped`, the first 60 characters of each request, and in `already_done` the tools that had already changed something for them (nothing is undone). Other people's requests, other conversations, later messages, and schedules are untouched.
- **Recipient rules:** Defaults to the originating conversation. Profile members with `schedule.create` may target other registered Slack channels on the same profile; the owner approves the recipient and instruction at creation and approves each `Delivery draft` card (`schedule.deliver`) when the schedule fires. CLI users may schedule only to the current conversation; DM bindings cannot target arbitrary DMs; HTTP and service principals cannot manage user schedules.
- **Tool-initiated wakes (`_meta["bot/wake"]`):** A successful non-private MCP tool result may include `"_meta":{"bot/wake":{"at":"2030-01-01T12:00:00Z","instruction":"Check if files arrived","quiet":true}}`. Requires `effects: true`, `schedule.create` scope on the tool and current requester/agent, and verified prior step receipts. Schedules one wake to the originating conversation and strips `_meta["bot/wake"]` from model output. Holds the call if wake creation fails after an external effect.

### Passing Unhandled Events (`bot/pass`)

On authenticated Slack **direct-tool triggers**, a tool may decline an event so the broker advances to the next candidate trigger or fallback chat (ignored and stripped on model, delegation, HTTP, cron, and wake calls):

```json
{"content":[],"isError":false,"_meta":{"bot/pass":true}}
```

- **Strict shape:** Requires top-level `_meta["bot/pass"]: true`, empty `content`, `isError: false`, and no `structuredContent` or extra `_meta` keys (`bot/wake`, etc.). Any extra field closes the candidate as `invalid_pass` without advancing.
- **No prior side effects:** Allowed only after pure reads. Any started/held/unknown effect step, outbox reply, or pending approval closes as `pass_after_effect`. Write-class tools without `effects: true` cannot pass; `effects: true` tools that recorded zero writes can pass. **Tools must log every external write via `effect.request` and never return `bot/pass` after writing**, because the host detects writes only through the effect ledger, outbox, and approvals.
- **Commit & privacy:** PASS confirmation, call conclusion, cursor advance, and audit commit atomically with distinct candidate call IDs (`<run>:tool`, `<run>:tool:1`, ...), and the marker is stripped from all outputs. On a `private: true` DM trigger, returning a valid empty PASS promotes the raw body and attachments to normal DM chat only when `private_pass: true` is declared; otherwise unpermitted passes hold in the private ledger. Tool errors, rejected approvals, and transient failures are not PASS.
