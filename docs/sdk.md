# Embedding Standalone SDK Crates (`bot-guard` · `bot-knowledge`)

English | [한국어](ko/sdk.md)

`bot-framework` follows a dual-layer design so projects can consume either the full zero-trust runtime (`bot serve`) or only the zero-dependency leaf crates directly in their own binary.

## When to Use `bot serve` vs Standalone Leaf Crates

| Need | Recommended Layer | Why |
|---|---|---|
| Multi-user bots with real credentials, approvals, durable PG queue, audit chain, and model isolation | Full runtime (`bot serve`) | Enforces all four security invariants across Slack, Telegram, CLI, HTTP, and OpenAI-compatible endpoints without writing host plumbing. |
| Custom domain bots owning their own control loop, channel UX (bursting, silence, streaming, human preemption), or local transaction DB | Standalone leaf crates (`bot-guard`, `bot-knowledge`) | Embeds deterministic L1 hard-floor guardrails and declarative folder knowledge with zero PostgreSQL, broker, or gateway coupling. |

## Dependency Contract

The three leaf crates (`bot-core`, `bot-guard`, `bot-knowledge`) have **zero internal `bot-*` runtime dependencies**:

```toml
[dependencies]
bot-guard = { git = "https://github.com/lee-lou2/bot-framework", package = "bot-guard" }
bot-knowledge = { git = "https://github.com/lee-lou2/bot-framework", package = "bot-knowledge" }
```

## Embedding `bot-guard`

Compile a `GuardPipeline` once from `GuardConfig` (YAML or Rust struct), supply trusted-only evidence in `TrustedCorpus`, and run `scrub`, `check_draft_with_context`, `salvage_with_context`, and fail-closed `check_pre_send` (or `check_enveloped_pre_send` when using nonce-tagged internal/customer separation):

```rust
use bot_guard::{GuardConfig, GuardPipeline, PreSendVerdict, TrustedCorpus};

let pipe = GuardPipeline::compile(GuardConfig::default())?;
let mut corpus = TrustedCorpus::default();
corpus.add_trusted_doc("Standard shipping is $12.");

let scrubbed = pipe.scrub("Standard shipping is **$12**.", &[]);
match pipe.check_pre_send(&scrubbed.text, &corpus) {
    PreSendVerdict::Allow(clean) => { /* send clean */ }
    PreSendVerdict::Block { fallback, violation_codes } => { /* log codes, send fallback */ }
}
```

## Embedding `bot-knowledge` with Live Reload

Use `KnowledgeEngine::from_folder` for static corpora or `ReloadableKnowledge::open` for long-lived services that refresh knowledge folders without restart. `ReloadableKnowledge::reload_if_changed` hashes folder contents (`FolderFingerprint`), compiles updated SQLite FTS5 sidecars outside the read lock, and swaps `Arc<KnowledgeEngine>` atomically only after lint and boot checks succeed (broken edits on disk fail closed and preserve the last valid snapshot):

```rust
use bot_knowledge::{QueryRequest, ReloadableKnowledge};
use std::path::Path;

let kb = ReloadableKnowledge::open(Path::new("./knowledge"), Path::new("/tmp/kb-idx"), "2026-06-01", None)?;
let hits = kb.snapshot().query(&QueryRequest::new("shipping fee", "2026-06-01"))?;
let _outcome = kb.reload_if_changed("2026-06-01")?;
```

## Structured Guard Metadata on HTTP Triggers

When calling `bot serve` through HTTP webhook triggers (`/{endpoint}/...` and `/{endpoint}/_requests/{id}`), guarded agent runs return an additive optional `result.guard` object alongside `result.text` (omitted when guardrails are disabled):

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

`guard.outcome` uses fixed PII-safe vocabulary (`ok`, `rewritten_ok`, `reviewer_revised_ok`, `input_routed`, `blocked`), with optional `route_code`, `codes`, `reviewer` (`passed`, `revised`, `abstained`, `failed_open`, `circuit_open`, `failed_closed`), and `envelope_stripped`.

Related: [Architecture](architecture.md) · [Guardrails](guardrails.md) · [Declarative Knowledge](knowledge.md) · [Gateway](gateway.md) · [Why](why.md)
