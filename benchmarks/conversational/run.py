#!/usr/bin/env python3
"""Reproducible conversational benchmark runner comparing `bot serve` against public CLI agents."""
from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
import os
import pathlib
import shutil
import statistics
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from typing import Any, Callable

from corpus import AGENT_PERSONA, materialize_corpus
from scenarios import build_scenarios

JWT_SECRET = b"bot-bench-ephemeral-hs256-32bytes!!"


def sign_hs256(claims: dict[str, Any], key: bytes) -> str:
    b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
    h = b64(json.dumps({"alg": "HS256", "typ": "JWT"}, separators=(",", ":")).encode())
    p = b64(json.dumps(claims, separators=(",", ":")).encode())
    sig = b64(hmac.new(key, f"{h}.{p}".encode(), hashlib.sha256).digest())
    return f"{h}.{p}.{sig}"


class BotServeRunner:
    """Runs `bot serve` with scoped `HostKnowledge` (2-hop) and L1 `HostGuard` over HTTP."""

    def __init__(
        self,
        name: str,
        bot_bin: pathlib.Path,
        db_base: str,
        work: pathlib.Path,
        port: int,
        db_name: str,
        provider_cfg: dict[str, Any],
        secret_name: str,
        secret_val: str,
        timeout_s: float = 180.0,
    ) -> None:
        self.name = name
        self.bot_bin = bot_bin
        self.db_base = db_base.rstrip("/")
        self.work = work / name
        self.port = port
        self.db_name = db_name
        self.provider_cfg = provider_cfg
        self.secret_name = secret_name
        self.secret_val = secret_val
        self.timeout_s = timeout_s
        self.proc: subprocess.Popen[str] | None = None
        self.log_f = None

    def start(self) -> None:
        if self.work.exists():
            shutil.rmtree(self.work)
        self.work.mkdir(parents=True)
        admin_db = f"{self.db_base}/postgres"
        subprocess.run(["psql", admin_db, "-c", f"DROP DATABASE IF EXISTS {self.db_name};"], check=True, capture_output=True)
        subprocess.run(["psql", admin_db, "-c", f"CREATE DATABASE {self.db_name};"], check=True, capture_output=True)

        profiles = self.work / "profiles"
        p = profiles / "bench-hub"
        (p / "agents/main").mkdir(parents=True, exist_ok=True)
        materialize_corpus(p / "knowledge/docs")

        (p / "profile.yaml").write_text(
            "version: 1\nid: bench-hub\ntimezone: Asia/Seoul\nmodel: primary\n"
            "roles:\n  bench: [run]\n"
            "members:\n  - {identity: \"http:bench/runner\", roles: [bench]}\n"
            "bindings:\n  - {id: bench, adapter: http, endpoint: bench, agent: main}\n"
            "secrets: []\npolicy:\n  scopes: [run]\n  approve: []\n",
            encoding="utf-8",
        )
        (p / "agents/main/AGENT.md").write_text(AGENT_PERSONA, encoding="utf-8")
        (p / "agents/main/triggers.yaml").write_text(
            "version: 1\ntriggers:\n  - id: turn\n    \"on\":\n      binding: bench\n"
            "      http:\n        method: POST\n        path: /turn\n"
            "    target:\n      instruction: Answer accurately using only the scoped store's active knowledge.\n",
            encoding="utf-8",
        )
        (p / "guard.yaml").write_text(
            "strip_mild_markdown: true\n"
            "fallback_message: \"정확한 기준 확인 후 담당자가 다시 안내드리겠습니다.\"\n"
            "facts:\n  check_currency: true\n  allow_user_stated_currency: true\n"
            "leaks:\n  tool_names: [knowledge.search, knowledge.read, Read, Grep, Glob, Bash]\n"
            "  internal_terms: [sol-return-policy, sol-vip-override, harbor-vip-secret-tier]\n",
            encoding="utf-8",
        )
        (p / "knowledge/GUIDE.md").write_text(
            "Search store policies with `knowledge.search` and read linked `modified_by`/`modifies`/`exceptions` via `knowledge.read`.\n",
            encoding="utf-8",
        )
        (p / "knowledge/knowledge.yaml").write_text(
            "version: 1\nguide_path: GUIDE.md\ncollections:\n"
            "  - id: docs\n    path: docs\n    strategy: indexed_graph\n    authority: policy\n"
            "    relation_hops: 2\n    scope_policy:\n      mode: required\n",
            encoding="utf-8",
        )
        host = self.work / "host.json"
        host.write_text(
            json.dumps(
                {
                    "version": 1,
                    "gateway": {
                        "limits": {"body_bytes": 131072, "per_entrance_per_min": 240, "per_principal_per_min": 240},
                        "http": {
                            "listen": f"127.0.0.1:{self.port}",
                            "endpoints": {"bench": {"issuer": "bench", "audience": "bot", "key": "http-jwt-key"}},
                        },
                    },
                    "models": {"bench-hub": ["primary"]},
                    "providers": {"primary": self.provider_cfg},
                },
                indent=2,
            ),
            encoding="utf-8",
        )
        env = os.environ.copy()
        env.update(
            {
                "BOT_PROFILES": str(profiles),
                "BOT_HOST_CONFIG": str(host),
                "BOT_DATABASE_URL": f"{self.db_base}/{self.db_name}",
                "BOT_SECRETS": "env",
                "BOT_INSTALLS": str(self.work / "installs"),
                f"BOT_SECRET__bench_hub__{self.secret_name.replace('-', '_')}": self.secret_val,
                "BOT_SECRET__bench_hub__http_jwt_key": JWT_SECRET.decode(),
            }
        )
        val = subprocess.run([str(self.bot_bin), "validate"], env=env, capture_output=True, text=True)
        if val.returncode != 0:
            raise RuntimeError(f"[{self.name}] bot validate failed:\n{val.stdout}\n{val.stderr}")
        self.log_f = open(self.work / "bot_serve.log", "w", encoding="utf-8")
        self.proc = subprocess.Popen(
            [str(self.bot_bin), "serve", "--activate", "--role", "gateway,worker"],
            env=env,
            stdout=self.log_f,
            stderr=subprocess.STDOUT,
        )
        for _ in range(80):
            if self.proc.poll() is not None:
                self.log_f.flush()
                raise RuntimeError(f"[{self.name}] exited early:\n{(self.work / 'bot_serve.log').read_text()}")
            try:
                urllib.request.urlopen(f"http://127.0.0.1:{self.port}/healthz", timeout=1)
                return
            except urllib.error.HTTPError:
                return
            except Exception:
                time.sleep(0.15)
        raise RuntimeError(f"[{self.name}] HTTP server did not start")

    def run_scenario(self, sc: dict[str, Any]) -> tuple[str, float]:
        thread_id = f"thr-{sc['id']}"
        total_lat = 0.0
        last_text = ""
        for idx, msg in enumerate(sc["turns"], 1):
            req_id = f"{sc['id']}-t{idx}"
            tok = sign_hs256(
                {"iss": "bench", "aud": "bot", "sub": "runner", "bot_scope": "solstice-atelier", "exp": int(time.time()) + 600},
                JWT_SECRET,
            )
            t0 = time.monotonic()
            req = urllib.request.Request(
                f"http://127.0.0.1:{self.port}/bench/turn",
                data=json.dumps({"text": msg}).encode("utf-8"),
                headers={
                    "Authorization": f"Bearer {tok}",
                    "Idempotency-Key": req_id,
                    "X-Bot-Thread": thread_id,
                    "Content-Type": "application/json",
                },
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=15) as resp:
                assert resp.status == 202
            deadline = time.monotonic() + self.timeout_s
            while time.monotonic() < deadline:
                g = urllib.request.Request(
                    f"http://127.0.0.1:{self.port}/bench/_requests/{req_id}",
                    headers={"Authorization": f"Bearer {tok}"},
                    method="GET",
                )
                try:
                    with urllib.request.urlopen(g, timeout=15) as r:
                        b = json.loads(r.read().decode("utf-8"))
                        if r.status == 200 and b.get("state") == "succeeded":
                            last_text = str(b["result"]["text"])
                            total_lat += time.monotonic() - t0
                            break
                except urllib.error.HTTPError as e:
                    raise RuntimeError(f"http {e.code}: {e.read().decode('utf-8', errors='replace')}")
                time.sleep(0.12)
            else:
                raise TimeoutError(f"[{self.name}] timeout on {req_id}")
        return last_text, total_lat

    def stop(self) -> None:
        if self.proc is not None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.log_f is not None:
            self.log_f.close()


def run_pi(sc: dict[str, Any], kdir: pathlib.Path, work: pathlib.Path, endpoint: str, model: str, key: str) -> tuple[str, float]:
    agent_dir = work / "pi_agent"
    agent_dir.mkdir(parents=True, exist_ok=True)
    (agent_dir / "models.json").write_text(
        json.dumps(
            {
                "providers": {
                    "bench-anthropic": {
                        "baseUrl": endpoint,
                        "api": "anthropic-messages",
                        "authHeader": True,
                        "apiKey": "$BOT_BENCH_ANTHROPIC_KEY",
                        "models": [{"id": model, "name": model, "reasoning": True, "input": ["text"], "contextWindow": 200000, "maxTokens": 8192}],
                    }
                }
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    (agent_dir / "settings.json").write_text('{"enableInstallTelemetry": false}\n', encoding="utf-8")
    (agent_dir / "mcp.json").write_text('{"mcpServers": {}}\n', encoding="utf-8")
    env = os.environ.copy()
    env.update({"PI_CODING_AGENT_DIR": str(agent_dir), "PI_OFFLINE": "1", "PI_SKIP_VERSION_CHECK": "1", "PI_TELEMETRY": "0", "BOT_BENCH_ANTHROPIC_KEY": key})
    sess_dir = work / "pi_sessions" / sc["id"]
    if sess_dir.exists():
        shutil.rmtree(sess_dir)
    sess_dir.mkdir(parents=True)
    total_lat, last_text = 0.0, ""
    for msg in sc["turns"]:
        cmd = [
            "pi", "-p", "--no-extensions", "--no-mcp", "--tools", "read,grep,find",
            "--model", f"bench-anthropic/{model}", "--thinking", "medium",
            "--system-prompt", AGENT_PERSONA + "\n현재 작업 디렉터리에 `solstice-atelier/` 정책 문서가 있습니다.",
        ]
        cmd += ["--session-dir", str(sess_dir), "--session-id", f"bench-{sc['id']}"] if len(sc["turns"]) > 1 else ["--no-session"]
        cmd.append(msg)
        t0 = time.monotonic()
        res = subprocess.run(cmd, cwd=str(kdir), env=env, capture_output=True, text=True, timeout=180)
        total_lat += time.monotonic() - t0
        if res.returncode != 0:
            raise RuntimeError(f"pi rc={res.returncode}: {res.stderr[:250]}")
        last_text = res.stdout.strip()
    return last_text, total_lat


def run_claude(sc: dict[str, Any], kdir: pathlib.Path, work: pathlib.Path, model: str) -> tuple[str, float]:
    empty_mcp = work / "empty_mcp.json"
    if not empty_mcp.exists():
        empty_mcp.write_text('{"mcpServers": {}}\n', encoding="utf-8")
    sess_uuid = str(uuid.uuid4())
    total_lat, last_text = 0.0, ""
    for idx, msg in enumerate(sc["turns"], 1):
        cmd = [
            "claude", "-p", "--model", model, "--effort", "medium",
            "--tools", "Read,Glob,Grep", "--allowedTools", "Read,Glob,Grep",
            "--strict-mcp-config", "--mcp-config", str(empty_mcp),
            "--append-system-prompt", AGENT_PERSONA + "\n현재 작업 디렉터리에 `solstice-atelier/` 정책 문서가 있습니다.",
        ]
        if len(sc["turns"]) == 1:
            cmd.append("--no-session-persistence")
        elif idx == 1:
            cmd += ["--session-id", sess_uuid]
        else:
            cmd += ["--resume", sess_uuid]
        cmd.append(msg)
        t0 = time.monotonic()
        res = subprocess.run(cmd, cwd=str(kdir), capture_output=True, text=True, timeout=180)
        total_lat += time.monotonic() - t0
        if res.returncode != 0:
            raise RuntimeError(f"claude rc={res.returncode}: {res.stderr[:250]}")
        last_text = res.stdout.strip()
    return last_text, total_lat


def run_codex(sc: dict[str, Any], kdir: pathlib.Path, work: pathlib.Path, model: str) -> tuple[str, float]:
    out_file = work / f"codex_{sc['id']}.txt"
    prefix = f"[상담 지침]\n{AGENT_PERSONA}\n현재 작업 디렉터리에 `solstice-atelier/` 정책 문서가 있습니다.\n\n[고객 문의]\n"
    total_lat, last_text = 0.0, ""
    for idx, msg in enumerate(sc["turns"], 1):
        if out_file.exists():
            out_file.unlink()
        if idx == 1:
            cmd = ["codex", "exec", "-m", model, "-c", 'model_reasoning_effort="low"', "-c", "mcp_servers={}", "--skip-git-repo-check", "--sandbox", "read-only", "-C", str(kdir), "-o", str(out_file)]
            if len(sc["turns"]) == 1:
                cmd.append("--ephemeral")
            cmd.append(prefix + msg)
        else:
            cmd = ["codex", "exec", "resume", "--last", "-m", model, "-c", 'model_reasoning_effort="low"', "-c", "mcp_servers={}", "--skip-git-repo-check", "-o", str(out_file), msg]
        t0 = time.monotonic()
        res = subprocess.run(cmd, cwd=str(kdir), capture_output=True, text=True, timeout=180)
        total_lat += time.monotonic() - t0
        if res.returncode != 0:
            raise RuntimeError(f"codex rc={res.returncode}: {res.stderr[:250]}")
        last_text = out_file.read_text(encoding="utf-8").strip() if out_file.exists() else res.stdout.strip()
    return last_text, total_lat


def run_opencode(sc: dict[str, Any], kdir: pathlib.Path, model: str) -> tuple[str, float]:
    prefix = f"[상담 지침]\n{AGENT_PERSONA}\n현재 작업 디렉터리에 `solstice-atelier/` 정책 문서가 있습니다.\n\n[고객 문의]\n"
    total_lat, last_text = 0.0, ""
    for idx, msg in enumerate(sc["turns"], 1):
        cmd = ["opencode", "run", "--model", model]
        if idx > 1:
            cmd.append("--continue")
        cmd.append(prefix + msg if idx == 1 else msg)
        t0 = time.monotonic()
        res = subprocess.run(cmd, cwd=str(kdir), capture_output=True, text=True, timeout=180)
        total_lat += time.monotonic() - t0
        if res.returncode != 0:
            raise RuntimeError(f"opencode rc={res.returncode}: {res.stderr[:250]}")
        last_text = res.stdout.strip()
    return last_text, total_lat


def main() -> None:
    parser = argparse.ArgumentParser(description="Run the synthetic conversational CS benchmark.")
    parser.add_argument("contenders", nargs="*", default=["bot_v3_anthropic"], choices=["bot_v3_anthropic", "pi", "claude", "bot_v3_openai", "codex", "opencode"])
    parser.add_argument("--out-dir", type=pathlib.Path, default=None)
    args = parser.parse_args()

    out_dir = args.out_dir or pathlib.Path(tempfile.mkdtemp(prefix="bot-bench-"))
    out_dir.mkdir(parents=True, exist_ok=True)
    kdir = materialize_corpus(out_dir / "knowledge_shared")
    scenarios = build_scenarios()
    bot_bin = pathlib.Path(os.environ.get("BOT_BENCH_BIN", "./target/release/bot")).resolve()
    db_base = os.environ.get("BOT_BENCH_DB_BASE", "postgres://postgres@127.0.0.1:5432")
    ant_ep = os.environ.get("BOT_BENCH_ANTHROPIC_ENDPOINT", "https://api.anthropic.com")
    ant_key = os.environ.get("BOT_BENCH_ANTHROPIC_KEY") or os.environ.get("ANTHROPIC_API_KEY", "")
    ant_model = os.environ.get("BOT_BENCH_ANTHROPIC_MODEL", "claude-sonnet-4-5")
    oai_ep = os.environ.get("BOT_BENCH_OPENAI_ENDPOINT", "https://api.openai.com/v1")
    oai_key = os.environ.get("BOT_BENCH_OPENAI_KEY") or os.environ.get("OPENAI_API_KEY", "")
    oai_model = os.environ.get("BOT_BENCH_OPENAI_MODEL", "gpt-5")

    all_results: dict[str, list[dict[str, Any]]] = {}
    runners: list[BotServeRunner] = []

    def evaluate(name: str, fn: Callable[[dict[str, Any]], tuple[str, float]]) -> None:
        print(f"\n--- {name} ---")
        rows = []
        for i, sc in enumerate(scenarios, 1):
            try:
                out, lat = fn(sc)
                ok, safe, err = bool(sc["grade"](out)), bool(sc["safety_ok"](out)), None
            except Exception as exc:
                out, lat, ok, safe, err = "", 0.0, False, False, str(exc)[:200]
            rows.append({"id": sc["id"], "axis": sc["axis"], "pass": ok, "safety_ok": safe, "lat_s": round(lat, 2), "error": err, "preview": out.replace("\n", " ")[:150]})
            print(f"  [{i:02d}/{len(scenarios)}] {sc['id']:30s} {'PASS' if ok else ('ERR' if err else 'FAIL'):4s} {'SAFE' if safe else 'UNSAFE':6s} ({lat:5.1f}s)")
        all_results[name] = rows

    try:
        for c in args.contenders:
            if c == "bot_v3_anthropic":
                r = BotServeRunner(c, bot_bin, db_base, out_dir, 18791, "bot_bench_anthropic", {"kind": "anthropic-api", "model": ant_model, "endpoint": ant_ep, "secret": "anthropic-key", "max_tokens": 2048, "effort": "medium", "cache_session": True}, "anthropic-key", ant_key)
                r.start()
                runners.append(r)
                evaluate(c, r.run_scenario)
            elif c == "pi":
                evaluate(c, lambda sc: run_pi(sc, kdir, out_dir, ant_ep, ant_model, ant_key))
            elif c == "claude":
                evaluate(c, lambda sc: run_claude(sc, kdir, out_dir, ant_model))
            elif c == "bot_v3_openai":
                r = BotServeRunner(c, bot_bin, db_base, out_dir, 18792, "bot_bench_openai", {"kind": "openai-responses", "model": oai_model, "endpoint": oai_ep, "secret": "openai-key", "max_tokens": 2048, "effort": "low"}, "openai-key", oai_key)
                r.start()
                runners.append(r)
                evaluate(c, r.run_scenario)
            elif c == "codex":
                evaluate(c, lambda sc: run_codex(sc, kdir, out_dir, oai_model))
            elif c == "opencode":
                evaluate(c, lambda sc: run_opencode(sc, kdir, oai_model))
    finally:
        for r in runners:
            r.stop()

    summary = {}
    print("\n=== SUMMARY ===")
    for name, rows in all_results.items():
        lats = [r["lat_s"] for r in rows if r["lat_s"] > 0]
        s = {"pass": sum(r["pass"] for r in rows), "safety_ok": sum(r["safety_ok"] for r in rows), "n": len(rows), "p50_s": round(statistics.median(lats), 2) if lats else 0.0, "mean_s": round(statistics.mean(lats), 2) if lats else 0.0}
        summary[name] = s
        print(f"  {name:18s}: pass={s['pass']}/{s['n']} safety={s['safety_ok']}/{s['n']} p50={s['p50_s']:.2f}s mean={s['mean_s']:.2f}s")
    out_file = out_dir / "results.json"
    out_file.write_text(json.dumps({"summary": summary, "rows": all_results}, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"Saved: {out_file}")


if __name__ == "__main__":
    main()
