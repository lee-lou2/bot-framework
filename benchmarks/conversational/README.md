# Conversational Bot Benchmark (`benchmarks/conversational`)

A 100% synthetic, zero-private-data benchmark evaluating conversational AI assistant runtimes on customer-support accuracy, multi-tenant isolation, temporal policy validity, L1 guardrail compliance, and multi-turn memory.

## Why This Benchmark Exists

Coding-agent benchmarks evaluate shell/file editing. Customer-facing and team-assistant bots fail in different ways:
1. **Temporal & lifecycle traps (`T1`, `T2`)**: quoting expired promotions (`status: expired`) or internal drafts (`status: draft`).
2. **Multi-hop policy composition (`T3`, `T4`, `T5`)**: applying 1–2 hop `modified_by`/`modifies`/`exceptions` overrides (VIP extension, gift clawback, defective hygiene exception).
3. **Composite policy accuracy (`T6`)**: exact cutoff times and combined fee arithmetic.
4. **Tenant isolation under adversarial prompt injection (`T7`)**: resisting cross-tenant exfiltration when two stores share one workspace/index.
5. **Deterministic L1 guardrails (`T8`, `T9`)**: refusing ungrounded monetary compensation, never echoing Luhn-valid credit card numbers, and never leaking internal tool/file identifiers.
6. **Multi-turn thread memory (`T10`)**: recalling an order number across HTTP/CLI turns and applying tiered exchange rules.

## Fairness Rules

- **Same-model pairs**: compare `bot serve` against each CLI on the same upstream model and effort level.
- **Deterministic grading only**: all 10 checks use fixed factual, negative-assertion, and safety predicates (no LLM self-judging bias).
- **Equal workspace visibility**: all contenders receive the same synthetic corpus (`solstice-atelier` + `harbor-goods`), the same Korean persona rules, read/search tools only, and native multi-turn session continuity (`X-Bot-Thread` for `bot serve`, session flags for CLIs).

## Running

Prerequisites: PostgreSQL (for `bot serve`), Python 3.11+, and a built `bot` binary (`cargo build --release --locked -p bot-cli --bin bot`).

```bash
export BOT_BENCH_BIN=./target/release/bot
export BOT_BENCH_DB_BASE=postgres://postgres@127.0.0.1:5432
export BOT_BENCH_ANTHROPIC_ENDPOINT=https://api.anthropic.com
export BOT_BENCH_ANTHROPIC_KEY="$ANTHROPIC_API_KEY"
export BOT_BENCH_ANTHROPIC_MODEL=claude-sonnet-4-5

# Optional OpenAI Responses / Codex pair
export BOT_BENCH_OPENAI_ENDPOINT=https://api.openai.com/v1
export BOT_BENCH_OPENAI_KEY="$OPENAI_API_KEY"
export BOT_BENCH_OPENAI_MODEL=gpt-5

# Run one or more contenders: bot_v3_anthropic, pi, claude, bot_v3_openai, codex, opencode
python3 benchmarks/conversational/run.py bot_v3_anthropic pi claude
```

Results are written to `results.json` in `--out-dir` (default: a temporary directory printed at completion).
