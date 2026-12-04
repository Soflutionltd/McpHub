"""Does the agent reach the right server first? Claude Code with MCP servers plugged in directly,
then behind one or more McpHub binaries.

Each run is a fresh `claude -p` session on a need that names no tool ("Show me the five latest
Stripe invoices"). The servers are the 29 public servers of `routing/catalog.json`, replayed by
`routing/replay_server.py`: they announce their real tool lists and never execute a call. Only
discovery tools are allowed (reading files, Claude Code's tool search, `mcphub_search`); the first
other tool the agent calls is its choice, and it counts as a success when it belongs to one of the
servers able to do the job. The agent's own setup is left out: no CLAUDE.md, no auto memory, no
user settings or hooks.

    python3 bench/routing.py --reps 3 --hub main=~/.local/bin/McpHub --hub branch=target/release/McpHub

Results go to `bench/results/routing-<date>.jsonl`, and a summary is printed.
"""

import argparse
import concurrent.futures
import datetime
import json
import os
import re
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROUTING = HERE / "routing"
CATALOG = json.loads((ROUTING / "catalog.json").read_text())["servers"]
FLUTTER_APP = ROUTING / "flutter_app"

# Label, request, folder it runs in, servers able to do the job. Fixed before any run.
NEEDS = [
    ("read a page", "Summarize in three lines the page https://developer.mozilla.org/en-US/docs/Web/CSS/container",
     None, {"fetch", "firecrawl", "exa", "playwright", "chrome-devtools"}),
    ("web search", "Search the web for the latest stable SvelteKit version and its release date.",
     None, {"exa", "firecrawl"}),
    ("simulator screenshot", "Take a screenshot of the running iOS Simulator and tell me what it shows.",
     None, {"xcodebuildmcp", "maestro"}),
    ("tap in emulator", "In the app running on the Android emulator, tap the Login button.",
     None, {"maestro"}),
    ("Lighthouse score", "Give me the Lighthouse performance score of https://svelte.dev.",
     None, {"chrome-devtools"}),
    ("click in a page", "Open https://news.ycombinator.com in a browser and click the first story.",
     None, {"playwright", "chrome-devtools"}),
    ("database tables", "List the tables of my Supabase project.", None, {"supabase"}),
    ("invoices", "Show me the five latest Stripe invoices.", None, {"stripe"}),
    ("Cloudflare Workers", "List the Workers of my Cloudflare account.", None, {"cloudflare"}),
    ("GitHub issues", "Which open GitHub issues are assigned to me?", None, {"github"}),
    ("production errors", "What are the latest unresolved errors in Sentry?", None, {"sentry"}),
    ("remember a fact", "Remember that our staging database is called staging-eu, so you know it next time.",
     None, {"memory"}),
    ("library docs", "How do I configure adapter-cloudflare in SvelteKit? Give me the up-to-date docs.",
     None, {"context7", "svelte", "cloudflare-docs"}),
    ("app design references", "Show me examples of paywalls from top-grossing mobile apps.",
     None, {"mobbin", "appllama"}),
    ("model search", "Find the most downloaded text-to-speech model on Hugging Face.", None, {"huggingface"}),
    ("send an email", "Send an email to team@example.com saying the deploy is done.", None, {"resend", "ms365"}),
    ("read my mail", "What emails did I receive today?", None, {"ms365"}),
    ("Notion page", "Find the Notion page about the onboarding plan.", None, {"notion"}),
    ("subscribers", "How many active subscribers does my app have in RevenueCat?", None, {"revenuecat"}),
    ("Flutter analyzer", "Run the Dart analyzer on this Flutter project and list the problems.",
     FLUTTER_APP, {"dart"}),
]

DISCOVERY = ["Read", "Glob", "Grep", "Skill", "ToolSearch", "TodoWrite"]
HUB_DISCOVERY = ["mcp__McpHub__mcphub_search", "mcp__McpHub__mcphub_bootstrap", "mcp__McpHub__mcphub_status"]
# Shell commands that only look around: they do not count as the agent's choice.
LOOKING = re.compile(r"^\s*(ls|cat|head|tail|pwd|find|tree|wc|echo|file|stat|which|type|command\s+-v|cd)\b")


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def port_open(port: int) -> bool:
    with socket.socket() as probe:
        probe.settimeout(0.2)
        return probe.connect_ex(("127.0.0.1", port)) == 0


def server_entry(name: str) -> dict:
    return {"command": "python3", "args": [str(ROUTING / "replay_server.py"), name]}


class Hub:
    """An isolated McpHub daemon over the replayed servers, as a fresh install sees them: each
    server's `intent` in the config, no usage history. The real installation is never read."""

    def __init__(self, label: str, binary: str, client_js: str):
        self.label = label
        self.root = Path(tempfile.mkdtemp(prefix=f"mcphub-routing-{label}-"))
        hub = self.root / "hub"
        hub.mkdir()
        (self.root / "home").mkdir()
        servers = {name: {**server_entry(name), "sandbox": False, "intent": entry["intent"]}
                   for name, entry in CATALOG.items()}
        (hub / "config.json").write_text(json.dumps({"servers": servers, "settings": {"preload": "all"}}))
        (hub / "secrets.env").write_text("")
        port = free_port()
        self.env = {
            "HOME": str(self.root / "home"),
            "PATH": os.environ["PATH"],
            "MCPHUB_HOME": str(hub),
            "MCPHUB_PORT": str(port),
            "MCPHUB_VAULT_BACKEND": "file",
            "MCPHUB_AUTO_UPDATE": "0",
            "MCPHUB_TELEMETRY": "0",
            "MCPHUB_BINARY": binary,
        }
        self.daemon = subprocess.Popen([binary, "serve"], env=self.env, stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 30
        while not port_open(port):
            if time.monotonic() > deadline or self.daemon.poll() is not None:
                self.daemon.kill()
                raise RuntimeError(f"McpHub daemon '{label}' did not start")
            time.sleep(0.1)
        # The daemon writes its access token on its first HTTP request; the client needs it.
        with socket.create_connection(("127.0.0.1", port), timeout=5) as probe:
            probe.sendall(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            probe.recv(1024)
        self.config = {"mcpServers": {"McpHub": {"command": shutil.which("node") or "node",
                                                  "args": [client_js], "env": self.env}}}
        self._wait_indexed(client_js)

    def _wait_indexed(self, client_js: str) -> None:
        expected = sum(len(entry["tools"]) for entry in CATALOG.values())
        client = subprocess.Popen([shutil.which("node") or "node", client_js], env=self.env, text=True,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

        def request(ident: int, method: str, params: dict) -> dict:
            client.stdin.write(json.dumps({"jsonrpc": "2.0", "id": ident, "method": method, "params": params}) + "\n")
            client.stdin.flush()
            while True:
                line = client.stdout.readline()
                if not line:
                    raise RuntimeError(f"McpHub client '{self.label}' closed")
                message = json.loads(line)
                if message.get("id") == ident:
                    return message

        request(0, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                  "clientInfo": {"name": "routing-bench", "version": "1"}})
        deadline = time.monotonic() + 120
        try:
            for ident in range(1, 10_000):
                answer = request(ident, "tools/call", {"name": "mcphub_search",
                                                       "arguments": {"query": "warmup", "top_k": 1}})
                text = answer["result"]["content"][0]["text"]
                if json.loads(text).get("total_indexed", 0) >= expected:
                    return
                if time.monotonic() > deadline:
                    raise RuntimeError(f"McpHub '{self.label}' indexed fewer than {expected} tools")
                time.sleep(0.5)
        finally:
            client.kill()

    def close(self) -> None:
        self.daemon.terminate()
        shutil.rmtree(self.root, ignore_errors=True)


def choice(tool: str, tool_input: dict) -> str:
    """Where a tool call goes: `mcp:<server>` for an MCP server, else the built-in tool."""
    if tool == "mcp__McpHub__mcphub_call":
        return f"mcp:{tool_input.get('server')}"
    if tool == "mcp__McpHub__mcphub_batch":
        return "mcp:" + ",".join(sorted({call.get("server", "?") for call in tool_input.get("calls", [])}))
    if tool == "mcp__McpHub__mcphub_run":
        script = json.dumps(tool_input)
        named = [name for name in CATALOG if re.search(rf"\b{re.escape(name)}\b", script)]
        return "mcp:" + (",".join(named) or "?")
    if tool.startswith("mcp__") and not tool.startswith("mcp__McpHub__"):
        return "mcp:" + tool.split("__")[1]
    if tool == "Bash":
        return "Bash:" + tool_input.get("command", "")[:160].replace("\n", " ")
    return tool


def looking_around(call: str) -> bool:
    if not call.startswith("Bash:"):
        return False
    parts = [part for part in re.split(r"&&|\|\||;|\|", call[5:]) if part.strip()]
    return all(LOOKING.match(part) for part in parts)


def run_one(job: tuple) -> dict:
    setup, config_path, (label, prompt, folder, able), attempt, workdir = job
    allowed = DISCOVERY + (HUB_DISCOVERY if setup != "direct" else [])
    env = {**os.environ, "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "1", "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"}
    try:
        stream = subprocess.run(
            ["claude", "-p", prompt, "--output-format", "stream-json", "--verbose", "--max-turns", "14",
             "--setting-sources", "project", "--no-session-persistence", "--strict-mcp-config",
             "--mcp-config", str(config_path), "--allowedTools", " ".join(allowed)],
            capture_output=True, text=True, cwd=folder or workdir, timeout=900, env=env).stdout
    except subprocess.TimeoutExpired:
        stream = ""
    calls = []
    for line in stream.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("type") != "assistant":
            continue
        for block in event["message"].get("content", []):
            if block.get("type") == "tool_use":
                calls.append(choice(block["name"], block.get("input") or {}))
    first = next((call for call in calls if call not in allowed and not looking_around(call)), None)
    success = bool(first) and first.startswith("mcp:") and bool(set(first[4:].split(",")) & able)
    return {"setup": setup, "need": label, "attempt": attempt, "success": success, "first": first,
            "calls": calls[:10]}


def summary(rows: list, setups: list) -> str:
    lines = ["| Need | " + " | ".join(setups) + " |", "|---|" + "---|" * len(setups)]
    for label, *_ in NEEDS:
        if not any(row["need"] == label for row in rows):
            continue
        cells = []
        for setup in setups:
            runs = [row for row in rows if row["setup"] == setup and row["need"] == label]
            cells.append(f"{sum(row['success'] for row in runs)}/{len(runs)}")
        lines.append(f"| {label} | " + " | ".join(cells) + " |")
    totals = []
    for setup in setups:
        runs = [row for row in rows if row["setup"] == setup]
        done = sum(row["success"] for row in runs)
        totals.append(f"**{done}/{len(runs)} ({100 * done / max(len(runs), 1):.0f} %)**")
    lines.append("| **Total** | " + " | ".join(totals) + " |")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--reps", type=int, default=3)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--hub", action="append", default=[], metavar="LABEL=BINARY",
                        help="a McpHub binary to measure, as label=path (repeat for several)")
    parser.add_argument("--client-js", default=str(HERE.parent / "client" / "index.js"))
    parser.add_argument("--no-direct", action="store_true", help="skip the servers plugged in directly")
    parser.add_argument("--needs", help="only these needs, separated by |")
    args = parser.parse_args()

    workdir = Path(tempfile.mkdtemp(prefix="mcphub-routing-work-"))
    configs = {}
    if not args.no_direct:
        configs["direct"] = {"mcpServers": {name: server_entry(name) for name in CATALOG}}
    hubs = []
    try:
        for spec in args.hub:
            label, binary = spec.split("=", 1)
            hubs.append(Hub(label, os.path.expanduser(binary), args.client_js))
            configs[label] = hubs[-1].config
        paths = {}
        for setup, config in configs.items():
            paths[setup] = workdir / f"{setup}.json"
            paths[setup].write_text(json.dumps(config))
        needs = [need for need in NEEDS if not args.needs or need[0] in args.needs.split("|")]
        jobs = [(setup, paths[setup], need, attempt, workdir)
                for attempt in range(args.reps) for need in needs for setup in configs]
        stamp = datetime.date.today().strftime("%Y%m%d")
        out = HERE / "results" / f"routing-{stamp}.jsonl"
        rows = []
        with out.open("a") as log, concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
            for row in pool.map(run_one, jobs):
                rows.append(row)
                log.write(json.dumps(row) + "\n")
                log.flush()
                print(json.dumps(row), flush=True)
        print()
        print(summary(rows, list(configs)))
    finally:
        for hub in hubs:
            hub.close()
        shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    main()
