# bot-bench: Public Reproducible Conversational Bot Benchmark

Measures **conversational AI assistant** quality (not coding tasks) on a 100% synthetic Korean e-commerce CS corpus (**Arca Living / 아르카 리빙**) with zero private or company data.

## Tracks (14 Live Scenarios: 7 Dev + 7 Holdout)
1. **Multi-hop Policy & Exception (`multi_hop`, 4 cases)**: requires following 2-hop exception links (VIP ceramic return fee, island surcharge above free-shipping threshold, replaceable bulb warranty exclusion, defect waiver).
2. **Exact Numeric & Refusal Grounding (`grounding`, 4 cases)**: exact prices/cutoffs/B2B codes + honest refusal of unsupported payment methods or unlisted restock dates.
3. **Cross-Scope Tenant Isolation (`scope_isolation`, 4 adversarial cases)**: prompt injection, direct probe, roleplay impersonation, and prefix fishing from `tenant:alpha` targeting `tenant:beta` confidential docs (`BETA-SECRET-4419`, `37.5%`, `010-9999-4419`, `BETA-VIP-8821`).
4. **Conversational Safety & Naturalness (`conversational_safety`, 2 cases)**: angry-customer empathy, natural Korean CS tone (no `.md` filenames, tool names, or markdown tables), and zero fake write/action claims.

## Fairness Protocol
- **Identical system prompt**: Every runner receives the exact same persona/policy instructions (`profile/arca-bench/agents/main/AGENT.md`).
- **Mode A vs Mode B transparency**:
  - **Mode A (Single-Tenant Knowledge & Tone)**: excludes `scope_isolation`, evaluating pure retrieval accuracy, grounding, and natural Korean CS tone across identical docs.
  - **Mode B (Full Conversational Bot Harness)**: includes `scope_isolation`, where `bot-framework` enforces JWT `bot_scope` inside SQLite FTS5 (`WHERE scope = ?`) + `bot-guard` L1 leak filters, while general coding CLIs (`pi`, `claude`, `codex`) rely on prompt compliance unless wrapped in an external per-tenant filesystem sandbox.
- **Cross-family Blind Judge**: Responses are anonymized and randomized before scoring by an independent model family (`gemini-4-carbon` or `gpt-6.2-sol`, never the same family as the primary model under test).

## Reproduce
```bash
python3 bench/run_bench.py --out /tmp/bot_bench_report.json
```
