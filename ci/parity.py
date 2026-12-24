#!/usr/bin/env python3
"""wire request parity harness: capture what pi and sa send to the model.

each agent runs in a throwaway workspace against a local openai-compatible mock that
records the request body and replies with a scripted stream. the normalised captures are
diffed against committed goldens, and the reference agent's capabilities are checked
against the candidate. no network and no model cost.
"""

from __future__ import annotations

import argparse
import difflib
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
GOLDEN_DIR = REPO / "ci" / "parity" / "golden"

MODEL = "parity-model"
PROMPT = "read note.txt and reply"
SCENARIOS = ("basic", "tool", "compaction")
COMPACTION_TURNS = 5
LONG_TEXT = "word " * 4000
SUMMARY_TEXT = "parity summary"

CORE_TOOLS = ("bash", "edit", "find", "grep", "read", "write")
CONTEXT_MARKER = "PARITY_MARKER"
SKILL_MARKER = "PARITY_SKILL_SUMMARY"
NOTE_MARKER = "PARITY_NOTE"
PROBE_MARKER = "Think it through, then answer"


def has_tools(body: dict) -> bool:
    """a model turn carries the tool list; a probe or a compaction call does not."""
    return bool(body.get("tools"))


def is_probe(body: dict) -> bool:
    return not has_tools(body) and PROBE_MARKER in json.dumps(body)


def relevant(body: dict) -> bool:
    return not is_probe(body)


def last_role(body: dict) -> str:
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return ""
    last = messages[-1]
    return last.get("role", "") if isinstance(last, dict) else ""


def system_text(body: dict) -> str:
    parts = []
    for message in body.get("messages", []):
        if message.get("role") != "system":
            continue
        parts.append(content_text(message.get("content")))
    return "\n".join(parts)


def content_text(content) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        out = []
        for part in content:
            if isinstance(part, dict):
                out.append(part.get("text", ""))
            elif isinstance(part, str):
                out.append(part)
        return "".join(out)
    return ""


class Mock:
    """records every chat completion request and replays a scripted answer."""

    def __init__(self, scenario: str, agent: str) -> None:
        self.scenario = scenario
        self.agent = agent
        self.context_limit = 128000
        if scenario == "compaction":
            self.context_limit = 8000
        self.requests: list[dict] = []
        self.turns = 0
        self.tool_results = 0
        self.lock = threading.Lock()
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args) -> None:
                del format, args

            def do_GET(self) -> None:
                if self.path.rstrip("/").endswith("/models"):
                    self.json_reply(
                        {
                            "object": "list",
                            "data": [
                                {
                                    "id": MODEL,
                                    "object": "model",
                                    "context_length": mock.context_limit,
                                }
                            ],
                        }
                    )
                else:
                    self.send_error(404)

            def do_POST(self) -> None:
                length = int(self.headers.get("content-length", "0"))
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw)
                except ValueError:
                    body = {"raw": raw.decode("utf-8", "replace")}
                number = 0
                with mock.lock:
                    mock.requests.append(body)
                    if has_tools(body):
                        mock.turns += 1
                        number = mock.turns
                        if last_role(body) == "tool":
                            mock.tool_results += 1
                usage = mock.usage_for(body)
                if body.get("stream"):
                    self.stream_reply(mock.reply(body, number), usage)
                else:
                    self.json_reply(mock.unary_reply(body, number, usage))

            def json_reply(self, payload: dict) -> None:
                raw = json.dumps(payload).encode()
                self.send_response(200)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def stream_reply(self, chunk: dict, usage: int) -> None:
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                for index, delta in enumerate(chunk["deltas"]):
                    last = index == len(chunk["deltas"]) - 1
                    payload = {
                        "id": "chatcmpl-parity",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": MODEL,
                        "choices": [
                            {
                                "index": 0,
                                "delta": delta,
                                "finish_reason": chunk["finish_reason"] if last else None,
                            }
                        ],
                    }
                    if last:
                        payload["usage"] = {
                            "prompt_tokens": usage,
                            "completion_tokens": 2,
                            "total_tokens": usage + 2,
                        }
                    self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")
                    self.wfile.flush()
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def usage_for(self, body: dict) -> int:
        if self.scenario != "compaction":
            return 10
        if self.agent == "sa":
            return 7000
        if last_role(body) == "tool" and self.tool_results == 1:
            return 4500
        return 10

    def reply(self, body: dict, number: int) -> dict:
        if not has_tools(body):
            if is_probe(body):
                return self.simple("ok")
            if self.scenario == "compaction":
                return self.simple(SUMMARY_TEXT)
            return self.simple("ok")
        if self.scenario == "compaction":
            if last_role(body) != "tool":
                return self.tool_call(number)
            if self.tool_results == 1:
                return self.simple(LONG_TEXT)
            return self.simple("ok")
        if self.scenario == "tool" and number == 1:
            return self.tool_call(number)
        return self.simple("done")

    def unary_reply(self, body: dict, number: int, usage: int) -> dict:
        """the same answer as one non-streaming chat.completion, for a unary call."""
        chunk = self.reply(body, number)
        content = []
        tool_calls = []
        for delta in chunk["deltas"]:
            if delta.get("content") is not None:
                content.append(delta["content"])
            tool_calls.extend(delta.get("tool_calls", []))
        message = {"role": "assistant", "content": "".join(content) or None}
        if tool_calls:
            message["tool_calls"] = tool_calls
        return {
            "id": "chatcmpl-parity",
            "object": "chat.completion",
            "created": 0,
            "model": MODEL,
            "choices": [
                {
                    "index": 0,
                    "message": message,
                    "finish_reason": chunk["finish_reason"],
                }
            ],
            "usage": {
                "prompt_tokens": usage,
                "completion_tokens": 2,
                "total_tokens": usage + 2,
            },
        }

    @staticmethod
    def tool_call(number: int) -> dict:
        return {
            "deltas": [
                {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": f"call_parity_{number}",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": '{"path":"note.txt"}',
                            },
                        }
                    ],
                }
            ],
            "finish_reason": "tool_calls",
        }

    @staticmethod
    def simple(text: str) -> dict:
        return {
            "deltas": [
                {"role": "assistant", "content": text},
            ],
            "finish_reason": "stop",
        }

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def write_fixture(root: Path) -> Path:
    workspace = root / "workspace"
    workspace.mkdir()
    (workspace / "AGENTS.md").write_text(f"# parity fixture\n{CONTEXT_MARKER}\n")
    (workspace / "note.txt").write_text(f"{NOTE_MARKER}\n")
    skill = (
        "---\n"
        "name: parity-demo\n"
        f"description: {SKILL_MARKER}\n"
        "---\n\n"
        "A fixture skill for the parity harness.\n"
    )
    for relative in ("skills/parity-demo/SKILL.md", ".agents/skills/parity-demo/SKILL.md"):
        path = workspace / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(skill)
    return workspace


def base_env(root: Path, port: int) -> dict[str, str]:
    home = root / "home"
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("PI_") and not key.startswith("SA_")
    }
    env.update(
        {
            "HOME": str(home),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local" / "state"),
            "XDG_RUNTIME_DIR": str(root / "run"),
            "OPENAI_API_TOKEN": "test",
            "OPENAI_API_ENDPOINT": f"http://127.0.0.1:{port}/v1",
            "NO_COLOR": "1",
        }
    )
    for path in (home, home / ".cache", home / ".config", home / ".local" / "state", root / "run"):
        path.mkdir(parents=True, exist_ok=True)
    return env


def run_command(command: list[str], cwd: Path, env: dict[str, str]) -> None:
    completed = subprocess.run(
        command,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    if completed.returncode != 0:
        tail = (completed.stdout + "\n" + completed.stderr).strip().splitlines()[-20:]
        raise RuntimeError(
            f"{command[0]} failed ({completed.returncode}):\n" + "\n".join(tail)
        )


class SaRpc:
    """newline-delimited json-rpc over `sa --standalone rpc --stdio`."""

    def __init__(self, fixture: Path, env: dict[str, str], sa_bin: str) -> None:
        self.proc = subprocess.Popen(
            [sa_bin, "--standalone", "rpc", "--stdio"],
            cwd=fixture,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.next_id = 0
        self.frames: queue.Queue[str | None] = queue.Queue()
        self.pending: list[dict] = []
        self.stderr: list[str] = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            self.frames.put(line)
        self.frames.put(None)

    def _read_stderr(self) -> None:
        assert self.proc.stderr is not None
        self.stderr.extend(self.proc.stderr)

    def _frame(self, timeout: float) -> dict:
        try:
            line = self.frames.get(timeout=timeout)
        except queue.Empty as error:
            tail = "".join(self.stderr).splitlines()[-10:]
            raise RuntimeError(
                "sa rpc timed out:\n" + "\n".join(tail)
            ) from error
        if line is None:
            tail = "".join(self.stderr).splitlines()[-20:]
            raise RuntimeError("sa rpc closed:\n" + "\n".join(tail))
        return json.loads(line)

    def call(self, method: str, params: dict) -> dict:
        self.next_id += 1
        request_id = self.next_id
        assert self.proc.stdin is not None
        self.proc.stdin.write(
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "method": method,
                    "params": params,
                }
            )
            + "\n"
        )
        self.proc.stdin.flush()
        while True:
            frame = self._frame(60)
            if "method" in frame:
                self.pending.append(frame)
                continue
            if frame.get("id") != request_id:
                continue
            if frame.get("error"):
                raise RuntimeError(f"sa rpc {method} failed: {frame['error']}")
            result = frame.get("result", {})
            return result if isinstance(result, dict) else {}

    def wait_turn(self, turn_id: str) -> None:
        while True:
            if self.pending:
                frame = self.pending.pop(0)
            else:
                frame = self._frame(60)
            params = frame.get("params", {})
            if frame.get("method") != "event" or not isinstance(params, dict):
                continue
            kind = params.get("kind")
            payload = params.get("payload", {})
            if kind not in ("turn.completed", "turn.interrupted"):
                continue
            if isinstance(payload, dict) and payload.get("turn_id") != turn_id:
                continue
            if kind == "turn.interrupted":
                raise RuntimeError(f"sa turn interrupted: {payload}")
            return

    def close(self) -> None:
        if self.proc.stdin is not None:
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.terminate()
            self.proc.wait(timeout=5)


def run_sa(
    fixture: Path, root: Path, port: int, sa_bin: str, scenario: str
) -> None:
    env = base_env(root, port)
    env["SA_MODEL"] = MODEL
    if scenario != "compaction":
        run_command([sa_bin, "--standalone", "run", "-p", PROMPT], fixture, env)
        return
    rpc = SaRpc(fixture, env, sa_bin)
    try:
        rpc.call(
            "hello",
            {"protocol": 1, "client": "parity", "client_version": "0.1.0"},
        )
        created = rpc.call("session.create", {"cwd": str(fixture)})
        session_id = created["session_id"]
        rpc.call("events.subscribe", {"session_id": session_id, "from_seq": 0})
        for number in range(1, COMPACTION_TURNS + 1):
            started = rpc.call(
                "turn.start",
                {
                    "session_id": session_id,
                    "prompt": f"step {number}",
                    "detach": False,
                },
            )
            rpc.wait_turn(started["turn_id"])
    finally:
        rpc.close()


def run_pi(
    fixture: Path, root: Path, port: int, pi_bin: str, scenario: str
) -> None:
    env = base_env(root, port)
    agent_dir = root / "pi-agent"
    agent_dir.mkdir()
    compaction = scenario == "compaction"
    models = {
        "providers": {
            "parity": {
                "baseUrl": f"http://127.0.0.1:{port}/v1",
                "api": "openai-completions",
                "apiKey": "test",
                "models": [
                    {
                        "id": MODEL,
                        "name": "Parity",
                        "reasoning": False,
                        "input": ["text"],
                        "contextWindow": 8000 if compaction else 128000,
                        "maxTokens": 1024 if compaction else 4096,
                    }
                ],
            }
        }
    }
    (agent_dir / "models.json").write_text(json.dumps(models))
    if compaction:
        (agent_dir / "settings.json").write_text(
            json.dumps(
                {
                    "compaction": {
                        "enabled": True,
                        "reserveTokens": 4000,
                        "keepRecentTokens": 100,
                    }
                }
            )
        )
    env["PI_CODING_AGENT_DIR"] = str(agent_dir)
    command = [
        pi_bin,
        "--agent-dir",
        str(agent_dir),
        "--approve",
        "--no-extensions",
        "--no-prompt-templates",
        "--no-themes",
        "--no-mcp",
        "--model",
        "parity/parity-model",
        "--mode",
        "json",
    ]
    if compaction:
        command += [
            "--session-dir",
            str(root / "sessions"),
            "--session-id",
            "parity-session",
        ]
        prompts = ["step 1", "step 2"]
    else:
        command.append("--no-session")
        prompts = [PROMPT]
    for prompt in prompts:
        run_command([*command, "-p", prompt], fixture, env)


def normalise(body: dict, replacements: list[tuple[str, str]]) -> dict:
    text = json.dumps(body, sort_keys=True)
    for old, new in replacements:
        text = text.replace(json.dumps(old)[1:-1], new)
    # store hashes differ between machines and rebuilds; keep the package and version.
    text = re.sub(r"/nix/store/[a-z0-9]{32}-", "<nix>/", text)
    return json.loads(text)


def capture(agent: str, scenario: str, sa_bin: str, pi_bin: str) -> list[dict]:
    root = Path(tempfile.mkdtemp(prefix=f"sa-parity-{agent}-{scenario}-"))
    mock = Mock(scenario, agent)
    try:
        fixture = write_fixture(root)
        if agent == "sa":
            run_sa(fixture, root, mock.port, sa_bin, scenario)
        else:
            run_pi(fixture, root, mock.port, pi_bin, scenario)
        turns = [request for request in mock.requests if relevant(request)]
        if not turns:
            raise RuntimeError(f"{agent} sent no turn request ({len(mock.requests)} raw)")
        replacements = [
            (str(fixture), "<workspace>"),
            (str(root / "pi-agent"), "<agent>"),
            (str(root), "<tmp>"),
        ]
        return [normalise(request, replacements) for request in turns]
    finally:
        mock.stop()
        shutil.rmtree(root, ignore_errors=True)


def golden_path(agent: str, scenario: str) -> Path:
    return GOLDEN_DIR / f"{agent}-{scenario}.json"


def check_golden(agent: str, scenario: str, captures: list[dict], accept: bool) -> bool:
    path = golden_path(agent, scenario)
    payload = json.dumps(captures, indent=2, sort_keys=True) + "\n"
    if accept:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(payload)
        return True
    if not path.exists():
        print(f"FAIL {agent}/{scenario}: missing golden {path.relative_to(REPO)}")
        print("  run with --accept to create it")
        return False
    expected = path.read_text()
    if expected == payload:
        return True
    print(f"FAIL {agent}/{scenario}: wire request differs from {path.relative_to(REPO)}")
    diff = difflib.unified_diff(
        expected.splitlines(keepends=True),
        payload.splitlines(keepends=True),
        fromfile=str(path.relative_to(REPO)),
        tofile="current",
    )
    print("".join(list(diff)[:120]))
    print("  review the diff, then run with --accept to update the golden")
    return False


def first_system(body: dict) -> str:
    return system_text(body)


def tool_index(body: dict) -> dict[str, dict]:
    tools = {}
    for tool in body.get("tools", []):
        function = tool.get("function", tool)
        name = function.get("name", "")
        tools[name] = {
            "description": function.get("description", ""),
            "parameters": function.get("parameters", {}),
        }
    return tools


def history_shape(body: dict) -> tuple[bool, bool]:
    """whether the request carries an assistant tool call and its result."""
    called = False
    answered = False
    for message in body.get("messages", []):
        role = message.get("role")
        if role == "assistant" and message.get("tool_calls"):
            called = True
        if role == "tool" and NOTE_MARKER in content_text(message.get("content")):
            answered = True
    return called, answered


def capabilities(captures: list[dict]) -> dict[str, bool]:
    first = captures[0]
    system = first_system(first)
    tools = tool_index(first)
    called, answered = history_shape(captures[-1]) if len(captures) > 1 else (False, False)
    return {
        "context": CONTEXT_MARKER in system,
        "skill": SKILL_MARKER in system,
        "tools": all(name in tools for name in CORE_TOOLS),
        "tool_history": called and answered,
        "system": bool(system.strip()),
    }


CAPABILITY_CHECKS = {
    "system": "system prompt is non-empty",
    "context": "project context (AGENTS.md) is in the system prompt",
    "skill": "discovered skill is in the system prompt",
    "tools": "core tools (bash, edit, find, grep, read, write) are offered",
    "tool_history": "tool call and result are replayed in history",
}


def schema_failures(agent: str, captures: list[dict]) -> list[str]:
    failures = []
    tools = tool_index(captures[0])
    for name, tool in sorted(tools.items()):
        if not tool["description"].strip():
            failures.append(f"{agent}: tool {name} has no description")
        params = tool["parameters"]
        if params.get("type") != "object":
            failures.append(f"{agent}: tool {name} parameters are not an object")
        properties = params.get("properties", {})
        if not isinstance(properties, dict):
            failures.append(f"{agent}: tool {name} has no properties map")
            continue
        for required in params.get("required", []):
            if required not in properties:
                failures.append(f"{agent}: tool {name} requires unknown {required}")
    return failures


def report(agent: str, scenario: str, captures: list[dict]) -> None:
    first = captures[0]
    options = {
        key: value
        for key, value in first.items()
        if key not in ("messages", "tools", "model")
    }
    print(
        f"  {agent}/{scenario}: {len(captures)} request(s), "
        f"{len(first_system(first))} system chars, "
        f"{len(first.get('tools', []))} tools, options={json.dumps(options, sort_keys=True)}"
    )



def summary_requests(captures: list[dict]) -> list[dict]:
    return [body for body in captures if not has_tools(body)]


def summary_replayed(captures: list[dict]) -> bool:
    seen = False
    for body in captures:
        text = json.dumps(body)
        if not has_tools(body):
            seen = True
        elif seen and SUMMARY_TEXT in text:
            return True
    return False


def compare_agents(results: dict[tuple[str, str], list[dict]]) -> list[str]:
    failures = []
    for scenario in SCENARIOS:
        sa = results.get(("sa", scenario))
        pi = results.get(("pi", scenario))
        if sa is None or pi is None:
            continue
        pi_caps = capabilities(pi)
        sa_caps = capabilities(sa)
        for name, description in CAPABILITY_CHECKS.items():
            if pi_caps[name] and not sa_caps[name]:
                failures.append(f"sa/{scenario}: lacks {description} (pi has it)")
        if scenario == "compaction":
            pi_summaries = summary_requests(pi)
            sa_summaries = summary_requests(sa)
            if pi_summaries and not sa_summaries:
                failures.append(
                    "sa/compaction: no summarisation request (pi sends one)"
                )
            if (
                pi_summaries
                and sa_summaries
                and NOTE_MARKER in json.dumps(pi_summaries[0])
                and NOTE_MARKER not in json.dumps(sa_summaries[0])
            ):
                failures.append(
                    "sa/compaction: summarisation prompt drops tool results (pi keeps them)"
                )
            if summary_replayed(pi) and not summary_replayed(sa):
                failures.append(
                    "sa/compaction: summary is not replayed into the next turn"
                )
        pi_tools = set(tool_index(pi[0]))
        sa_tools = set(tool_index(sa[0]))
        missing = sorted(pi_tools - sa_tools)
        extra = sorted(sa_tools - pi_tools)
        print(f"  tools pi-only: {missing}")
        print(f"  tools sa-only: {extra}")
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--agent",
        choices=("both", "pi", "sa"),
        default="both",
        help="which agent to capture (default: both, or only sa when pi is absent)",
    )
    parser.add_argument("--sa-bin", default=str(REPO / "target" / "debug" / "sa"))
    parser.add_argument("--pi-bin", default=shutil.which("pi") or "pi")
    parser.add_argument("--accept", action="store_true", help="rewrite goldens")
    args = parser.parse_args()

    if not Path(args.sa_bin).is_file():
        print(
            f"parity: {args.sa_bin} not found; build it with "
            "`nix develop -c cargo build -p sa`",
            file=sys.stderr,
        )
        return 2

    agents = ["sa", "pi"] if args.agent == "both" else [args.agent]
    if "pi" in agents and not shutil.which(args.pi_bin):
        if args.agent == "both":
            print("parity: pi not found, capturing sa only", file=sys.stderr)
            agents = ["sa"]
        else:
            print(f"parity: {args.pi_bin} not found", file=sys.stderr)
            return 2

    results: dict[tuple[str, str], list[dict]] = {}
    failures: list[str] = []
    for agent in agents:
        for scenario in SCENARIOS:
            print(f"capturing {agent}/{scenario}")
            try:
                captures = capture(agent, scenario, args.sa_bin, args.pi_bin)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                failures.append(f"{agent}/{scenario}: {error}")
                continue
            results[(agent, scenario)] = captures
            report(agent, scenario, captures)
            if not check_golden(agent, scenario, captures, args.accept):
                failures.append(f"{agent}/{scenario}: golden mismatch")
    for agent in agents:
        for scenario in SCENARIOS:
            captures = results.get((agent, scenario))
            if captures is not None:
                failures.extend(schema_failures(agent, captures))
    failures.extend(compare_agents(results))

    for failure in failures:
        print(f"FAIL {failure}")
    if args.accept:
        print("goldens updated; review the diff")
    if failures:
        return 1
    print("parity: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
