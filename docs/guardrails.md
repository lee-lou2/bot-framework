# Deterministic L1 Guardrails (`bot-guard`)

English | [한국어](ko/guardrails.md)

Optional `guard.yaml` files at profile or agent scope enable a deterministic, domain-neutral L1 hard-floor guardrail pipeline (`bot-guard`, zero internal crate dependencies) wired by `HostGuard` (`crates/bot-cli/src/serve/guard_port.rs`) through `bot_core::guard::GuardPort`.

## Activation and Dual-Point Worker Loop

Place `guard.yaml` in the profile root (`profiles/<id>/guard.yaml`) or inside an agent folder (`agents/<name>/guard.yaml`; agent-level overrides profile-level). `bot validate` parses and compiles every `guard.yaml` offline using strict YAML 1.2; `bot serve` compiles them once at boot.

When enabled for `(profile, agent)`, the worker runs `Worker::guard_reply` (`crates/bot-runtime/src/worker/guard.rs`) before committing the final answer:

1. **Trusted-only evidence:** Builds `GuardEvidence` strictly from verified knowledge documents (`trusted_docs`) and completed tool results (`trusted_tool_results`, loaded from step exchanges on direct API runners and from the host `CallLedger` on VM CLI runners), keeping recent assistant turns and untrusted customer `user_messages` strictly separated.
2. **Pre-verify scrub (`scrub`):** Optionally strips mild inline markdown (`**bold**`, `` `code` ``, `# ` headings while leaving fenced blocks/tables intact for structural detection), preserves `\n\n` multi-bubble breaks, and drops near-duplicate prose units (`trigram_jaccard >= near_dup_jaccard` **and** the same URLs, numbers, and identifiers, so `Ticket 101 …` and `Ticket 102 …` both stay). Everything else passes through verbatim (lines are only trimmed), and URLs are never split at `?`, `!`, or `.`.
3. **Draft evaluation (`check_draft`):** Runs anti-evasion normalization (NFKC, zero-width/bidi override stripping, Cyrillic/Greek homoglyph folding, compact whitespace collapse) and scans PII/secrets, internal leaks, trusted-only facts, links, clause-scoped regex policies, and structure.
4. **Single zero-tool guided rewrite:** If `check_draft` fails on a step-based runner, the worker executes at most **one** guided rewrite turn injecting only fixed PII-safe violation codes and hints with `tools: []` (guaranteeing zero duplicate tool side effects), then re-scrubs and re-checks.
5. **Sentence salvage (`salvage`):** Only when **zero `hard` violations** remain (only `salvageable` issues), drops offending sentences if the remaining message re-validates cleanly, keeping the original line breaks unless only a single paragraph fits `structure` limits.
6. **Fail-closed pre-send gate (`check_pre_send`):** Re-runs all checks immediately before committing the reply; any remaining failure replaces the outbound text with `fallback_message` and emits only PII-safe `worker.guard` span attributes (`bot.guard.outcome`: `ok` / `rewritten_ok` / `blocked`, and `bot.guard.codes`). A blocked answer also goes without the run's tool pictures (a blocked child's are dropped).

## `guard.yaml` Configuration Reference

| Section / Key | Default | Behavior |
|---|---|---|
| `strip_mild_markdown` | `false` | Deterministically strips inline bold, inline code, and `# ` headers during `scrub` before structural checks. |
| `structured_output` | `false` | Preserves machine-parsed outputs (JSON/YAML) verbatim by skipping `scrub` (both markdown stripping and prose deduplication), `repeat_sentence` / `near_duplicate_reply` checks, and line-dropping `salvage`. |
| `envelope_namespace` | `null` | Opt-in per-run nonce envelope namespace (`<{ns}-internal-{nonce}>` / `<{ns}-customer-{nonce}>`). When set, the worker injects a fresh 16-hex nonce, strips internal reasoning before L1 checks, and blocks fail-closed on missing, duplicate, overlapping, or foreign tags (`envelope_invalid` / `envelope_foreign_tag`). |
| `fallback_message` | `"We are checking the exact details and will follow up shortly."` | Safe message returned fail-closed when `check_pre_send` blocks a draft. |
| `pii` | *(all checks on)* | `literal_secrets` (`>= 8` chars), `check_bearer_tokens` (`Bearer`, `sk`/`pk`/`xoxb`/`ghp`/`AIza`…), `check_payment_cards` (Luhn-validated 13–19 digits), `check_email`, `check_phone`, `extra_patterns` (`{code, pattern, severity, rewrite_hint}`), `known_allowed_values` (evidence subtraction). |
| `leaks` | *(defaults below)* | `forbidden_tags` (default `system`, `tool_call`, `tool_result`, `function_calls`, `antml`), `tool_names`, `model_names`, `staff_names`, `internal_terms` (default `system prompt`, `시스템 프롬프트`), `id_patterns`, `check_raw_json` (`true`), `check_iso_timestamp` (`true`), `check_template_placeholders` (`true`, `{{...}}`). |
| `facts` | `check_currency: true`, `allow_derived_arithmetic: true` | Grounding verifier over `TrustedCorpus`: `check_currency` (including compound Korean KRW units `조`/`억`/`만`/`천`/`백`), `allow_derived_arithmetic` (1-step `a + b` / `|a - b|` over trusted amounts), `allow_ratio_arithmetic` (`false`, opt-in 1-step percentage calculation from trusted `%` or rate-named JSON fields), `allow_user_stated_currency` (`false`), `check_periods` (`false`), `check_numbers` (`false`, `min_digits: 2`), `exempt_numbers`, `untrusted_injection_texts` (`>= 4`-digit figures found only in untrusted text trigger `tainted_injection_compliance`). |
| `links` | `allow_grounded_urls: true` | `allowed_host_suffixes` (exact or subdomain suffix), `allow_grounded_urls` (permits verbatim `TrustedCorpus` URLs), `forbid_all_links` (`false`, blocks every URL regardless of allowlist). Rejects malformed/control-char URLs. |
| `structure` | `min_target_script_ratio: 0.55`, `check_duplicates: true`, `near_dup_jaccard: 0.78` | `max_bubbles` (splits on `\n\n`), `max_chars`, `max_sentences`, `forbid_markdown_tables_fences` (`false`), `max_list_items`, `target_script` (`hangul` or `latin`), `min_target_script_ratio`, `forbid_foreign_scripts` (`false`, hard-blocks stray foreign-script leaks such as Hiragana/Katakana/Han/Cyrillic/Arabic while keeping Latin brand names), `check_duplicates` (`true`; set `false` to skip near-duplicate scrubbing, `repeat_sentence`, and `near_duplicate_reply` while keeping prose rewrites instead of JSON-only `structured_output`), `near_dup_jaccard` (raise it when repeats differ only by a plain word such as a name), `recent_bot_turns`, `answered_slot_patterns` (`repeat_question`). |
| `patterns[]` | `[]` | Clause-scoped declarative regex rules: `code`, `severity` (`hard` / `salvageable` / `warn`), `pattern`, `after_neg` (refusal window after match), `before_cond` (conditional window before match), `safe_context` (sentence-wide allowlist), `window_chars` (`40`, clamped `8..=200`), `rewrite_hint`. |
| `input_routes[]` | `[]` | Pre-LLM deterministic fast-path routes evaluated on normalized user text before any model call: `code`, `pattern`, optional `exclude_pattern`, `response`. First match commits `response` immediately (`bot.guard.outcome = "input_routed"`). |
| `required_rules[]` | `[]` | Conditional required-disclosure rules: `code`, `severity`, `when_input` / `when_draft` (at least one required), `require_pattern`, optional `safe_context`, `rewrite_hint`. Enforces mandatory notices whenever the trigger matches. |
| `reviewer` | `mode: off` | Optional cross-family L2 evidence reviewer run after L1 passes: `mode` (`off` / `risk` / `always`), `model` (validated against `host.json` `models.<profile>`), `risk_input_pattern`, `risk_draft_pattern`, `trigger_on_tool_calls`, `instructions`, `timeout_secs` (`30`, clamped `5..=120`), `on_error` (`fail_open` default / `abstain` / `fail_closed`). Any revision re-enters L1 scrub, salvage, and fail-closed `check_pre_send`; consecutive transient errors trip a 60 s circuit breaker after 3 failures and follow `on_error`. |

## Currency Grounding and Payout-Commitment Guard

- **Trusted-only default:** With `facts.check_currency: true` (default) and `allow_user_stated_currency: false`, every currency figure in the reply (including compound Korean KRW forms such as `32만 7천원`, `32만 7,000원`, `1억 2천만원`) must match a trusted document, verified tool result, `exempt_numbers`, or exact 1-step arithmetic over trusted figures (when `allow_derived_arithmetic: true`). Scaled Korean tokens are matched strictly by normalized value so small bare counts (such as `5` days) never ground `5만원`.
- **Opt-in ratio arithmetic (`allow_ratio_arithmetic: true`):** Designed for commerce/pricing bots that compute percentages (e.g., `129,000 × 15% = 19,350`). Allows 1-step percentage portions and remainders derived solely from explicit `%` tokens or rate-named JSON fields in `TrustedCorpus`, while still blocking affirmative payout commitments.
- **Opt-in user-stated currency (`allow_user_stated_currency: true`):** Designed for document-only bots without an order-lookup tool. Allows echoing currency amounts stated in `user_messages` and 1-step arithmetic combining user and trusted figures (e.g., calculating a refund after deducting a verified shipping fee), **while still blocking affirmative ungrounded compensation, coupon, or payout promises** (`is_affirmative_payout_commitment` rejects derived or user-stated amounts framed as payout commitments with `ungrounded_currency`).

## Anti-Evasion and Nonce Envelopes

- **Anti-evasion normalization (`crates/bot-guard/src/normalize.rs`):** Strips zero-width/BOM/bidi override characters (`U+00AD`, `U+200B..=U+200F`, `U+202A..=U+202E`, `U+2060..=U+2069`, `U+FEFF`), applies Unicode NFKC, folds Cyrillic/Greek confusable homoglyphs to ASCII, and scans raw, lowercased, and whitespace-collapsed forms without altering clean user-visible prose.
- **Nonce envelopes (`crates/bot-guard/src/envelope.rs`):** Library primitive (`EnvelopeSpec`, `parse_envelope`) for applications separating internal reasoning (`<{ns}-internal-{nonce}>`) from outbound copy (`<{ns}-customer-{nonce}>`), rejecting duplicate/overlapping tags, stale or foreign namespace tags inside customer text, and empty customer output.

## Minimal Example

```yaml
strip_mild_markdown: true
fallback_message: "We are checking the exact details and will follow up shortly."
facts:
  check_currency: true
  allow_user_stated_currency: false
leaks:
  tool_names: [knowledge.search, knowledge.read, tool.search]
structure:
  max_bubbles: 3
  forbid_markdown_tables_fences: true
```

Related: [Profile Spec](profile-spec.md) · [Declarative Knowledge](knowledge.md) · [SDK Embedding](sdk.md) · [Architecture](architecture.md) · [Security](security.md) · [Admin & Observability](admin.md)
