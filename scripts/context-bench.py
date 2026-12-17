"""Offline context comparison. Pass a sanitized fixture and one or more binaries."""
import argparse
from contextlib import contextmanager, ExitStack
import hashlib
import json
from pathlib import Path
import runpy
import shutil
import socket
import statistics
import tempfile
import time

engine = runpy.run_path(str(Path(__file__).with_name("engine-bench.py")))
Agent = engine["Agent"]
encode = engine["encode"]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("fixture", type=Path)
parser.add_argument("binaries", type=Path, nargs="+")
parser.add_argument("--wired", action="store_true")
parser.add_argument("--categories", action="store_true",
                    help="Compare schemas and ordinary category words, then test category filters on the last binary")
modes = parser.add_mutually_exclusive_group()
modes.add_argument("--startup-only", action="store_true")
modes.add_argument("--paired", action="store_true")
args = parser.parse_args()
fixture = args.fixture.resolve()
binaries = [p.resolve() for p in args.binaries]
queries = ["deploy a cloudflare site", "take a screenshot of the iphone simulator",
           "send an email", "deploy a cloudflare site", "déployer un site Cloudflare",
           "create a skill", "edit a pdf", "review a pull request"]
original = engine["isolated_env"]


def prepare(root, binary, port):
    env = original(root, binary, port)
    hub = root / "hub"
    config = json.loads((fixture / "config.json").read_text())
    if not all(s == {"command": "/usr/bin/false"} for s in config["servers"].values()):
        raise ValueError("Only inert fixtures allowed")
    for name in ("config.json", "schema-cache.json"):
        shutil.copyfile(fixture / name, hub / name)
    shutil.copytree(fixture / "agents", hub / "agents")
    if args.wired:
        agents = hub / "agents"
        (agents / ".manifest.json").write_bytes(encode({
            "version": 1, "tools": ["claude", "cursor", "codex"], "entries": [],
            "agents_dir": str(agents), "inputs": "fixture"}))
        # Synthetic last sync with 16 unlinked names, no client commands.
        items = [{"type": "skill", "name": f"item-{i}", "origin": "perso",
                  "targets": {"cursor": i >= 16, "claude_code": i >= 16}}
                 for i in range(166)]
        (agents / "catalog.json").write_bytes(encode({"items": items}))
    return env


samples = {b: {} for b in binaries}
answers = {}


@contextmanager
def process(binary, root):
    def record(key, value):
        samples[binary].setdefault(key, []).append(value)
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        a = Agent("stdio", 0, root, binary, reserved.getsockname()[1], prepare=prepare)
    try:
        init_args = dict(engine["INIT"])
        if args.wired:
            init_args["clientInfo"] = {"name": "codex", "version": "fixture"}
        init = a.rpc("initialize", init_args)
        record("startup", engine["milliseconds"](a.start))
        record("init_bytes", len(encode(init)))
        a.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        a.process.stdin.flush()
        if args.wired:
            for name in ("cursor", "claude-code", "codex"):
                init_args["clientInfo"] = {"name": name, "version": "fixture"}
                line = a.rpc("initialize", init_args).get("instructions") or ""
                record(name + "_hint_bytes", len(line.encode()))
                assert "item-" not in line
        yield a, record
    finally:
        a.close()
    record("peak_KiB", a.rss_kib)
    record("cpu_ms", a.cpu_ms)


def measure(binary, agent, i, j, q):
    a, record = agent
    if q == "list":
        request = {"name": "mcphub_call", "arguments": {
            "server": "mcphub", "tool": "skills_list", "arguments": {}, "raw": True}}
    else:
        params = {"query": q}
        if j == 3:
            params["expand"] = True
        if args.wired:
            params["_mcphub_context"] = {"client": "codex", "session": "context-bench", "cwd": "/fixture"}
        request = {"name": "mcphub_search", "arguments": params}
    t = time.perf_counter_ns()
    response = a.rpc("tools/call", request)
    ms = engine["milliseconds"](t)
    raw = response["content"][0]["text"].encode()
    data = json.loads(raw)
    if i >= (2 if args.paired else 1):
        record("list" if q == "list" else "search", ms)
    if q == "list":
        ids = [(s["name"], s["origin"]) for s in data["skills"]]
        assert len(ids) == data["count"] > 0
        identity = encode(ids)
    else:
        ids = data["results"]
        assert data.get("total_indexed", 1) and (ids or args.wired)
        identity = raw
    digest = hashlib.sha256(identity).hexdigest()
    if answers.setdefault(q if q == "list" else j, digest) != digest:
        raise ValueError(f"{binary} response drift for {q}")
    if not i and len(samples[binary]["startup"]) == 1:
        print(binary.name, j, len(raw), len(ids), digest[:12], flush=True)


def measure_categories():
    queries = ["design", "code", "web", "business", "agents", "system", "security", "sécurité", "automation", "données"]
    times = {b: [] for b in binaries}
    membership = {}
    changed_order = set()

    def search(a, q, **kwargs):
        result = a.rpc("tools/call", {"name": "mcphub_search", "arguments": {"query": q, **kwargs}})
        return json.loads(result["content"][0]["text"])

    with ExitStack() as stack:
        agents = {}
        for route in ("client", "stdio"):
            sizes = []
            for b in binaries:
                root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
                if route == "stdio":
                    a, _ = stack.enter_context(process(b, root))
                    agents[b] = a
                else:
                    with socket.socket() as sock:
                        sock.bind(("127.0.0.1", 0))
                        a = Agent(route, 0, root, b, sock.getsockname()[1], prepare=prepare)
                    stack.callback(a.close)
                    a.rpc("initialize", engine["INIT"])
                    a.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
                    a.process.stdin.flush()
                sizes.append(len(encode(a.rpc("tools/list", {}))))
            print(route, "tools/list bytes", sizes, flush=True)
            assert sizes[-1] <= sizes[0]
        for i in range(22):
            for j, q in enumerate(queries):
                for b in binaries[::(-1 if (i+j) % 2 else 1)]:
                    start = time.perf_counter_ns()
                    data = search(agents[b], q)
                    if i >= 2:
                        times[b].append(engine["milliseconds"](start))
                        ids = [(x["server"], x["tool"], x.get("arguments", {}).get("name", ""))
                               for x in data["results"]]
                        previous = membership.setdefault(q, ids)
                        assert sorted(previous) == sorted(ids), q
                        if previous != ids:
                            changed_order.add(q)
        print("words with different tie order", sorted(changed_order))
        for b, measured in times.items():
            print(b.name, "category words", len(measured), round(statistics.median(measured), 4))
        a = agents[binaries[-1]]
        groups = search(a, "category:*")["categories"]
        assert [x["id"] for x in groups] == ["design", "code", "system", "business", "web", "security", "agents"]
        seen = set()
        for item in groups:
            key = item["id"]
            q = "category:" + key
            group = search(a, q)
            assert group["category"] == key
            aliases = {"system": "données", "web": "automation", "business": "marketing",
                       "agents": "ia", "code": "développement", "security": "sécurité"}
            if key in aliases:
                translated = search(a, "category:" + aliases[key])
                assert translated["category"] == key
                assert translated["results"] == group["results"]
            servers = set(group["available_servers"])
            assert all(x["server"] in servers | {"mcphub"} for x in group["results"])
            result = a.rpc("tools/call", {"name": "mcphub_call", "arguments": {
                "server": "mcphub", "tool": "skills_list", "arguments": {"category": key}, "raw": True}})
            listed = json.loads(result["content"][0]["text"])
            names = [s["name"] for s in listed["skills"]]
            assert not seen.intersection(names)
            seen.update(names)
            page = []
            while True:
                data = search(a, q, server="mcphub", offset=len(page), top_k=50)
                page.extend(row["arguments"]["name"] for row in data["results"])
                if not data["pagination"]["has_more"]:
                    break
                assert data["results"] and len(page) <= len(names)
            assert page == names
            print(key, len(servers), len(names))
        print("classified skills", len(seen))


if args.categories:
    measure_categories()
    raise SystemExit(0)


for n in range(40 if args.startup_only else (1 if args.paired else 7)):
    if args.paired:
        with ExitStack() as stack:
            agents = {}
            for b in binaries:
                home = Path(stack.enter_context(tempfile.TemporaryDirectory()))
                agents[b] = stack.enter_context(process(b, home))
            for i in range(42):
                for j, q in enumerate(queries + ["list", "list"]):
                    for b in binaries[::(-1 if (i+j) % 2 else 1)]:
                        measure(b, agents[b], i, j, q)
    else:
        for b in binaries[::(-1 if n % 2 else 1)]:
            with tempfile.TemporaryDirectory() as tmp, process(b, Path(tmp)) as agent:
                if not args.startup_only:
                    for i in range(11):
                        for j, q in enumerate(queries + ["list"]):
                            measure(b, agent, i, j, q)
for b, result in samples.items():
    for key, values in result.items():
        print(b.name, key, len(values), round(statistics.median(values), 4),
              round(sorted(values)[(95 * len(values) - 1) // 100], 4))
