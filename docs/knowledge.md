# Declarative Knowledge (`bot-knowledge`)

English | [한국어](ko/knowledge.md)

Optional `knowledge/knowledge.yaml` folders at profile or agent scope replace simple lexical file matching with a deterministic knowledge kernel (`bot-knowledge`, zero internal crate dependencies) wired by `HostKnowledge` (`crates/bot-cli/src/serve/knowledge.rs`) through `bot_core::knowledge::KnowledgePort`.

## Folder Layout and Activation

Place `knowledge/knowledge.yaml` (and optional `knowledge/GUIDE.md`) under the profile root or an agent folder (`agents/<name>/knowledge/`). An agent-level `knowledge.yaml` takes precedence over the profile-level folder for that agent; profiles without `knowledge.yaml` keep plain `knowledge/*.md` / `.txt` lexical retrieval (up to 8 docs / 32 KiB per request).

```text
profiles/support/knowledge/
  knowledge.yaml          # Manifest declaring collections, strategies, and scope policies
  GUIDE.md                # Optional navigation/policy guide injected into ## Knowledge Guide
  policies/*.md           # e.g. inline_cached policies
  catalog/*.md            # e.g. indexed_graph docs + optional JSONL catalogs
```

- **Offline lint (`bot validate`):** Parses `knowledge.yaml` and document front matter with strict YAML 1.2 (no duplicate keys, anchors, aliases, or multi-doc), checks boot lint rules against the profile's local date, and writes nothing to disk.
- **Boot sidecar (`bot serve`) & live reload (`ReloadableKnowledge`):** `bot serve` compiles read-only SQLite FTS5 sidecar indexes (`PRAGMA journal_mode = OFF`) under `$BOT_INSTALLS/knowledge/` (or a per-process temp dir when `BOT_INSTALLS` is unset) so profile source folders remain untouched. Standalone Rust embedders can use `ReloadableKnowledge` (`crates/bot-knowledge/src/reload.rs`) for content-hashed atomic hot reloads without restart.

## `knowledge.yaml` Manifest Reference

| Field | Default | Contract |
|---|---|---|
| `version` | *(required)* | Manifest version (`1`). |
| `guide_path` | `"GUIDE.md"` | Relative path to the guide Markdown file injected into `## Knowledge Guide`. |
| `collections[].id` | *(required)* | Unique collection identifier. |
| `collections[].path` | *(required)* | Relative directory inside `knowledge/` containing Markdown/JSONL files. |
| `collections[].strategy` | `auto` | One of `auto`, `inline_cached`, `indexed_graph`, `decision_tree`, `synced_source`. `auto` resolves to `inline_cached` while active corpus tokens (`ceil(chars * 0.95)`) stay `<= inline_token_limit`, else `indexed_graph`. |
| `collections[].authority` | `policy` | Conflict precedence tier: `canonical` > `policy` > `faq` > `mirror` (also accepts aliases `source_of_truth`/`sot`, `curated`/`playbook`, `qa`, `reference_mirror`). |
| `collections[].scope_policy` | `{mode: unscoped}` | `mode: unscoped` or `mode: required` with optional `field` (default `"scope"`) and `allowed` set. Enforced uniformly across all four strategies. |
| `collections[].inline_token_limit` | `25000` | Estimated token threshold for `strategy: auto` switching from `inline_cached` to `indexed_graph`. |
| `collections[].relation_hops` | `2` | Governing relation traversal depth (`1..=2` hops). |
| `collections[].on_expired` | `exclude` | `exclude` (warn at lint, exclude expired active docs at query time) or `reject_boot` (fail validation/boot on active docs past `valid_until`). |
| `collections[].jsonl_catalogs` | `[]` | Optional JSONL catalog files merged by `id`/`sku` (aliases, SKUs, summaries). |
| `collections[].tree_nodes_path`, `tree_items_path` | `null` | Node and item files for `decision_tree` collections. |
| `collections[].kind_default` | `null` | Default document `kind` when omitted from front matter. |

## Strategies and Runtime Retrieval

| Strategy | Storage & Prompt Injection | Tool Exposure & Behavior |
|---|---|---|
| `inline_cached` | Active, scope-filtered docs pre-rendered into static `## Knowledge` prompt prefix (prompt-cache friendly). Tracks earliest `valid_until` and auto-recompiles when dates advance. | No search tool required if all collections are `inline_cached`; full inline bodies automatically feed `GuardEvidence.trusted_docs`. |
| `indexed_graph` | Atomic read-only SQLite FTS5 sidecar (`Unicode NFKC` + Korean bigrams + compact SKU/alias keys + materialized 1–2 hop relation graph). | Exposes `knowledge.search` and `knowledge.read` via broker. |
| `decision_tree` | Hierarchical node/item corpus queried via deterministic scoring or an optional `DecisionOracle`. | Exposes `knowledge.search` and `knowledge.read`; abstains cleanly (`abstained: true`) when confidence is low or oracle is unavailable. |
| `synced_source` | External-mirror corpus indexed alongside optimistic-lock sync metadata (`source_system`, `remote_id`, `remote_hash`, `etag`, `synced_at`). | Exposes `knowledge.search` and `knowledge.read`; obeys `authority` conflict resolution so `mirror` never overrides `policy` or `canonical`. |

- **Snippet truncation (1,000 chars):** Search hits from `indexed_graph`, `inline_cached`, and `decision_tree` return excerpts clipped at **1,000 characters** with an explicit `...[truncated; call knowledge.read for full text]` marker (governing relation excerpts clip at 600 chars) so models never mistake a clipped policy or safety excerpt for the complete document.
- **Cross-collection authority & conflicts:** When multiple collections return matching entries, `KnowledgeEngine` resolves precedence strictly as `canonical` > `policy` > `faq` > `mirror` and surfaces `conflicts` and `authority_note` metadata.

## Document Front Matter, Validity, and Relations

Markdown files inside a collection accept optional `---`-delimited strict YAML 1.2 front matter:

| Key | Behavior |
|---|---|
| `id` (or `slug`), `kind`, `title` (or `name`), `category`, `summary` | Document identity and metadata (`id` prefixes `<kind>:` if unqualified; `title` falls back to first heading or stem). |
| `status`, `valid_from`, `valid_until` | Valid-time evaluation against inclusive `YYYY-MM-DD`: `active`, `draft`, `deprecated`, `upcoming`, or `expired`. Draft, deprecated, upcoming, and expired docs never appear in active inline packs or default active search hits. |
| `scope` (or `scope_policy.field`) | Tenant/workspace scope string checked fail-closed against the host-derived request scope. |
| `authority` | Optional per-document override (`canonical`, `policy`, `faq`, `mirror`; category `mirror`/`reference_mirror` or `policy:mirror-*` IDs force `mirror`). |
| `sku`, `aliases`, `keywords` | Indexed for exact SKU/alias lookup (normalized without spaces or hyphens). |
| `overrides`, `modifies`, `modified_by`, `exceptions`, `applies_to`, `related`, `policy_ref` | Typed relation edges (plus `shipping_policy`/`return_policy` shortcuts and `[[wikilink]]` or relative `./*.md` body links). Governing edges (`overrides`, `modifies`, `modified_by`, `exceptions`) traverse 1–2 hops and attach to both `knowledge.search` hits and `knowledge.read` results. |

## Host-Derived Scope Isolation

Models can never supply or override `scope`. Both worker context assembly (`crates/bot-runtime/src/worker/agent.rs`) and broker tool dispatch (`crates/bot-broker/src/service/knowledge.rs`) derive the effective scope strictly on the host:

1. Static agent `env.yaml` `BOT_KNOWLEDGE_SCOPE` takes precedence if set (never overridden by inbound claims).
2. Otherwise, the run's persisted `knowledge_scope` from an HS256-signed HTTP webhook JWT `bot_scope` claim (`crates/bot-store/migrations/0032_knowledge_scope.sql`, inherited by delegated children).
3. Collections with `scope_policy: {mode: required}` fail closed (`KnowledgeError::ScopeDenied` → `Error::Denied`) when no scope is present or when the scope is outside `allowed`; unscoped queries never see scoped documents.

## Boot Lint Codes

| Code | Severity | Meaning |
|---|---|---|
| `INVALID_YAML` | Error | Malformed manifest, front matter, or JSONL record. |
| `DUPLICATE_DOC_ID` | Error | Two documents share the same canonical `id`. |
| `MISSING_SCOPE`, `INVALID_SCOPE` | Error | Document in a `scope_policy.mode: required` collection lacks a scope or uses one outside `allowed`. |
| `BROKEN_LINK_REF` | Error | Active document references a missing relation target. |
| `EXPIRED_ACTIVE_DOC` | Warning / Error | Document has `status: active` with `valid_until < as_of_date` (Error when `on_expired: reject_boot`). |
| `EXPIRED_LINK_REF`, `CROSS_COLLECTION_CONFLICT`, `STRATEGY_TRANSITION_CLIFF`, `MISSING_GUIDE` | Warning | Active doc links to an expired doc, cross-collection conflict detected, `auto` collection nears its token cliff, or `GUIDE.md` is missing. |

Related: [Profile Spec](profile-spec.md) · [Architecture](architecture.md) · [MCP Tools](plugins.md) · [Guardrails](guardrails.md) · [Security](security.md)
