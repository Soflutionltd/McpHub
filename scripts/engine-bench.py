#!/usr/bin/env python3
"""Offline McpHub benchmark. See docs/engine-bench.md for the measurement contract."""

import argparse
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor


SCRIPT = Path(__file__).resolve()
MOCK = [sys.executable, "-I", "-S", str(SCRIPT), "mock"]
SERVER = "fixture"
ECHO = "echo_message"
LARGE = "large_report"
PAYLOAD = "0123456789abcdef" * 16384
CLIP = 60000
HANDLE = re.compile(r'"handle":"(r(?:0|[1-9][0-9]{0,38}))"')
LEGACY_LARGE_BYTES = 60360
TOOLS = [ECHO, LARGE] + [f"record_{index:03}" for index in range(126)]
ROUTES = ("direct", "stdio", "client")
INIT = {"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "engine-bench", "version": "1"}}
TIMEOUT = 30

# Reviewed against the pre-refactor binary. Update only after inspecting a deliberate
# change to the model-facing protocol, never from a timing run in CI.
REFERENCE = {
    "direct": {
        "instructions": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "tools": "382af8dba2d842b3677aba4698dc0f16bceaadc8b0192af484f58b98539a72f1",
        "echo": "5aa11ca4149b76ede853fbf9f87f372959ea212a004d889b92e7ab785d37d53d",
        "large": "3ebe2499a828e62bfb6f81d03aa948e9242a7e52e2288b71041ae706a2685d48",
    },
    "stdio": {
        "instructions": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "tools": "590c5812ae605fef98aad012bc7fd1bde3d886f21b1f13a272380b32d65c147f",
        "search": "d789e05b3c9422e52eaaa5d97a55c3b3f6b18802f5b9077cbf01e15344cc586f",
        "expanded": "dcbfb160b76477183bcb46ec41de27aee681d68f117c15c632c62789604c3541",
        "echo": "e7bc5ebda098661ccacac940c54101dec657ec3e5971e0b4dbd5009bf6768687",
        "large": "6519d9601500cbe4c8594f83056f972aa832e55a3bfab798c773cce4957a1c9c",
    },
    "client": {
        "instructions": "af8d1673851092c3477dbc821572236c9ef5995dd9c9578d62fc6393680522b9",
        "tools": "dab85341ddd4c09c5dbf3be3050c03878008b0f8e1500ad7b997065fb8dfcf7d",
        "search": "d1863726c7aa4d6ee7ba55bfada6d8ea826b7c6c99b25f23b2c2c965bb4775df",
        "expanded": "646d457653492b309da1673bf3ed66442123030538dfd3f875a1c9186896511c",
        "echo": "5aa11ca4149b76ede853fbf9f87f372959ea212a004d889b92e7ab785d37d53d",
        "large": "04c7fe6ec27db55d6ca84cf1256984c0e66ec7cf1f4ba33a4bf37521f49a5742",
        "raw": "3ebe2499a828e62bfb6f81d03aa948e9242a7e52e2288b71041ae706a2685d48",
    },
}


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def mock_server():
    catalog = [{
        "name": name, "description": f"Return fixture {name}.",
        "inputSchema": {"type": "object", "properties": {"message": {"type": "string"}}},
    } for name in TOOLS]
    for line in sys.stdin.buffer:
        request = json.loads(line)
        if "id" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            result = {"protocolVersion": request["params"]["protocolVersion"],
                      "capabilities": {"tools": {}}, "serverInfo": {"name": SERVER, "version": "1"}}
        elif method == "tools/list":
            result = {"tools": catalog}
        elif method == "tools/call":
            params = request["params"]
            if params["name"] not in (ECHO, LARGE):
                raise ValueError("Unexpected fixture tool")
            text = PAYLOAD if params["name"] == LARGE else params["arguments"]["message"]
            result = {"content": [{"type": "text", "text": text}]}
        elif method == "ping":
            result = {}
        else:
            raise ValueError(f"Unexpected fixture method: {method}")
        sys.stdout.buffer.write(encode({"jsonrpc": "2.0", "id": request["id"], "result": result}) + b"\n")
        sys.stdout.buffer.flush()


def isolated_env(root, binary, port):
    hub = root / "hub"
    hub.mkdir(parents=True)
    env = {"HOME": str(root), "PATH": "/usr/bin:/bin", "TMPDIR": str(root),
           "MCPHUB_HOME": str(hub), "MCPHUB_PROJECTS": str(hub / "projects.json"),
           "MCPHUB_AGENTS_DIR": str(hub / "agents"), "MCPHUB_VAULT_BACKEND": "file",
           "MCPHUB_AUTO_UPDATE": "0", "MCPHUB_TELEMETRY": "0", "MCPHUB_BINARY": str(binary),
           "MCPHUB_PORT": str(port), "MCPHUB_DAEMON_URL": f"stdio://127.0.0.1:{port}"}
    config = {
        "servers": {SERVER: {"command": MOCK[0], "args": MOCK[1:], "sandbox": False}},
        "settings": {"preload": "none", "preloadDelayMs": 0, "responseCache": {}},
    }
    (hub / "config.json").write_bytes(encode(config))
    return env


def milliseconds(start):
    return (time.perf_counter_ns() - start) / 1e6


class Agent:
    def __init__(self, route, index, root, binary, port, prepare=isolated_env):
        self.route = route
        self.index = index
        self.sequence = 0
        self.buffer = bytearray()
        env = prepare(root, binary, port)
        command = MOCK if route == "direct" else [binary, route]
        self.start = time.perf_counter_ns()
        self.process = subprocess.Popen(command, cwd=root, env=env, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

    def close(self):
        # wait4 is per child, unlike RUSAGE_CHILDREN's high-water mark across routes.
        self.process.stdin.close()
        self.process.stdout.close()
        deadline = time.monotonic() + TIMEOUT
        while True:
            pid, status, usage = os.wait4(self.process.pid, os.WNOHANG)
            if pid:
                self.process.returncode = os.waitstatus_to_exitcode(status)
                if self.process.returncode:
                    raise RuntimeError(f"{self.route} exited with {self.process.returncode}")
                self.cpu_ms = 1000 * (usage.ru_utime + usage.ru_stime)
                self.rss_kib = usage.ru_maxrss / (1024 if sys.platform == "darwin" else 1)
                return
            if time.monotonic() >= deadline:
                self.process.kill()
                self.process.wait()
                raise TimeoutError(f"{self.route} shutdown timed out")
            time.sleep(0.005)

    def receive(self):
        deadline = time.monotonic() + TIMEOUT
        stream = self.process.stdout
        while True:
            while b"\n" not in self.buffer:
                remaining = max(0, deadline - time.monotonic())
                if not select.select([stream], [], [], remaining)[0]:
                    raise TimeoutError(f"{self.route} response timed out")
                chunk = os.read(stream.fileno(), 65536)
                if not chunk:
                    raise RuntimeError(f"{self.route} closed stdout unexpectedly")
                self.buffer.extend(chunk)
            line, _, self.buffer = self.buffer.partition(b"\n")
            response = json.loads(line)
            if "id" in response:
                return response

    def rpc(self, method, params):
        self.sequence += 1
        request = {"jsonrpc": "2.0", "id": self.sequence, "method": method, "params": params}
        self.process.stdin.write(encode(request) + b"\n")
        self.process.stdin.flush()
        response = self.receive()
        if response["id"] != self.sequence or "error" in response or response["result"].get("isError"):
            tool = params.get("arguments", {}).get("tool")
            if self.route == "client" and tool in (LARGE, "read_result"):
                raise RuntimeError(f"client: {tool} failed")
            raise RuntimeError(f"{self.route} {method} failed: {str(response)[:500]}")
        return response["result"]

    def search(self, expand=False):
        return self.rpc("tools/call", {"name": "mcphub_search", "arguments": {
            "query": ECHO, "top_k": 1, "expand": expand,
        }})

    def call(self, name, message="", raw=False):
        params = {"name": name, "arguments": {"message": message}}
        if self.route != "direct":
            arguments = {"server": SERVER, "tool": name, "arguments": params["arguments"]}
            if raw:
                arguments["raw"] = True
            params = {"name": "mcphub_call", "arguments": arguments}
        return self.rpc("tools/call", params)

    def check_continuation(self, handle):
        for offset in range(CLIP, len(PAYLOAD), CLIP):
            response = self.rpc("tools/call", {"name": "mcphub_call", "arguments": {
                "server": "mcphub", "tool": "read_result",
                "arguments": {"handle": handle, "offset": offset},
            }})
            end = min(offset + CLIP, len(PAYLOAD))
            suffix = f"Next offset: {end}." if end < len(PAYLOAD) else "End of result."
            expected = {"content": [
                {"type": "text", "text": PAYLOAD[offset:end]},
                {"type": "text", "text": f"[McpHub] chars {offset} to {end} of {len(PAYLOAD)}. {suffix}"},
            ]}
            if encode(response) != encode(expected):
                raise ValueError(f"client: incorrect read_result at offset {offset}")

    def ready(self):
        init = self.rpc("initialize", INIT)
        self.initialize_ms = milliseconds(self.start)
        self.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        catalog = self.rpc("tools/list", {})
        self.list_ms = milliseconds(self.start)
        visible = {"instructions": init.get("instructions"), "tools": catalog}
        if self.route != "direct":
            # Catalog construction is asynchronous. Never benchmark the temporary fallback.
            deadline = time.monotonic() + TIMEOUT
            while True:
                search = self.search()
                info = json.loads(search["content"][0]["text"])
                if (info.get("total_indexed") == len(TOOLS) and info.get("results")
                        and info["results"][0]["tool"] == ECHO):
                    break
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"{self.route}: fixture catalog not ready: {str(info)[:400]}")
                time.sleep(0.01)
            visible["search"] = search
        self.catalog_ms = milliseconds(self.start)
        if self.route != "direct":
            visible["expanded"] = self.search(expand=True)
        visible["echo"] = self.call(ECHO, "Bonjour, café ☕")
        visible["large"] = self.call(LARGE)
        if self.route == "client":
            handle, self.large_size = normalize_clipped(visible["large"])
            self.check_continuation(handle)
            visible["raw"] = self.call(LARGE, raw=True)
        return {key: fingerprint(value) for key, value in visible.items()}

    def sample(self, count, scenario="warm"):
        durations = []
        large = scenario == "large"
        for index in range(count):
            message = f"agent-{self.index}-{scenario}-{index}"
            start = time.perf_counter_ns()
            response = self.call(LARGE if large else ECHO, message, raw=large and self.route == "client")
            durations.append(milliseconds(start))
            if response["content"][0]["text"] != (PAYLOAD if large else message):
                raise ValueError(f"{self.route}: incorrect tool output")
        return durations


def fingerprint(value):
    content = b"" if value is None else encode(value)
    return {"bytes": len(content), "sha256": hashlib.sha256(content).hexdigest()}


def normalize_clipped(response):
    """Measure first, then restore only the two handle fields to the pinned counter format."""
    blocks = response.get("content")
    if not isinstance(blocks, list) or len(blocks) != 2 or not isinstance(blocks[1], dict):
        raise ValueError("client: expected a clipped result and continuation note")
    note = blocks[1].get("text")
    handles = HANDLE.findall(note) if isinstance(note, str) else []
    if (len(handles) != 2 or handles[0] != handles[1] or int(handles[0][1:]) >= 2**128
            or note.count('"handle"') != 2):
        raise ValueError("client: invalid or inconsistent continuation handles")
    handle = handles[0]
    size = {"bytes": len(encode(response)), "digits": len(handle) - 1}
    blocks[1]["text"] = HANDLE.sub('"handle":"r1"', note)
    return handle, size


def comparable_content(report, route):
    content = report["content"][route]
    if route != "client" or "agent_sizes" not in content.get("large", {}):
        return content
    large = content["large"].copy()
    sizes = large.pop("agent_sizes")
    if (not sizes or len(sizes) != report["workload"]["agents"]
            or large["bytes"] != sizes[0]["bytes"]):
        raise ValueError("client: inconsistent clipped response measurements")
    for size in sizes:
        digits = size["digits"]
        if (size.keys() != {"bytes", "digits"} or type(digits) is not int or not 1 <= digits <= 39
                or type(size["bytes"]) is not int
                or size["bytes"] != LEGACY_LARGE_BYTES + 2 * (digits - 1)):
            raise ValueError("client: unexpected clipped response byte count")
    return {**content, "large": {**large, "bytes": LEGACY_LARGE_BYTES}}


def percentiles(metrics, name, durations):
    ordered = sorted(durations)
    for percentile in (50, 95):
        metrics[f"{name}_p{percentile}_ms"] = ordered[math.ceil(len(ordered) * percentile / 100) - 1]


def concurrent_calls(agents, count):
    barrier = threading.Barrier(len(agents) + 1, timeout=TIMEOUT)

    def run(agent):
        barrier.wait()
        return agent.sample(count, "parallel")

    with ThreadPoolExecutor(max_workers=len(agents)) as pool:
        futures = [pool.submit(run, agent) for agent in agents]
        start = time.perf_counter_ns()
        barrier.wait()
        durations = [duration for future in futures for duration in future.result()]
        return durations, len(durations) * 1000 / milliseconds(start)


def measure(route, root, port, binary, workload):
    agents = []
    metrics = {}
    with contextlib.ExitStack() as stack:
        for index in range(workload["agents"]):
            agent = Agent(route, index, root / str(index), binary, port)
            stack.callback(agent.close)
            messages = agent.ready()
            if index and messages != content:
                raise ValueError(f"{route}: non-deterministic content: {changed(content, messages)}")
            content = messages
            agent.sample(workload["warmup"], "warmup")
            agents.append(agent)
        for name in ("initialize", "list", "catalog"):
            percentiles(metrics, name, [getattr(agent, f"{name}_ms") for agent in agents])
        first = agents[0]
        percentiles(metrics, "warm", first.sample(workload["samples"]))
        percentiles(metrics, "large", first.sample(workload["large_samples"], "large"))
        parallel, throughput = concurrent_calls(agents, workload["samples"])
        percentiles(metrics, "parallel", parallel)
        metrics["parallel_calls_per_second"] = throughput
    metrics["cpu_ms"] = sum(agent.cpu_ms for agent in agents)
    metrics["peak_rss_kib"] = max(agent.rss_kib for agent in agents)
    if route == "client":
        content["large"]["bytes"] = first.large_size["bytes"]
        content["large"]["agent_sizes"] = [agent.large_size for agent in agents]
    return metrics, content


def benchmark(args):
    binary = args.binary.resolve(strict=True)
    if args.output.resolve() in (binary, SCRIPT):
        raise ValueError("Report path would overwrite the benchmark or binary")
    workload = {"agents": args.agents, "samples": args.samples, "large_samples": 20,
                "warmup": 10, "tools": len(TOOLS), "large_bytes": len(PAYLOAD)}
    metrics, content = {}, {}
    # A non-HTTP URL forces immediate stdio fallback. Also reserve the alternate
    # port without listening so a port-based probe cannot reach a running hub.
    with socket.socket() as reserved, tempfile.TemporaryDirectory(dir=args.output.parent.resolve()) as root:
        reserved.bind(("127.0.0.1", 0))
        port = reserved.getsockname()[1]
        for route in ROUTES:
            values, messages = measure(route, Path(root) / route, port, binary, workload)
            if route != "direct":
                for percentile in (50, 95):
                    key = f"warm_p{percentile}_ms"
                    values[f"overhead_p{percentile}_ms"] = values[key] - metrics["direct"][key]
            metrics[route], content[route] = values, messages
    report = {"version": 1, "platform": platform.system(), "machine": platform.machine(),
              "python": platform.python_version(), "workload": workload,
              "metrics": metrics, "content": content}
    args.output.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(json.dumps(metrics, indent=2))
    if args.check_content:
        for route, expected in REFERENCE.items():
            actual = {key: entry["sha256"] for key, entry in content[route].items()}
            if expected != actual:
                raise ValueError(f"{route}: visible content changed: {changed(expected, actual)}")
        print("Visible content matches the pre-refactor reference after checking continuation handles.")


def changed(before, after):
    return sorted(key for key in before.keys() | after.keys() if before.get(key) != after.get(key))


def compare(args):
    baseline, candidate = [json.loads(path.read_bytes()) for path in (args.baseline, args.candidate)]
    if baseline["version"] != 1 or candidate["version"] != 1 or baseline["workload"] != candidate["workload"]:
        raise ValueError("Different report versions or workloads")
    for key in ("platform", "machine", "python"):
        if baseline[key] != candidate[key]:
            print(f"Warning: {key} differs; timings may not be comparable", file=sys.stderr)
    failures = []
    for route in ROUTES:
        before = baseline["metrics"][route]
        after = candidate["metrics"][route]
        if before.keys() != after.keys():
            raise ValueError(f"{route}: different metric sets")
        for key, value in before.items():
            print(f"{route}.{key:30} {value:12.4f} -> {after[key]:12.4f}  delta {after[key] - value:+.4f}")
        for key in changed(comparable_content(baseline, route), comparable_content(candidate, route)):
            failures.append(f"{route}.{key}")
    if failures:
        raise ValueError(f"Visible content changed: {', '.join(failures)}")
    print("Identical deterministic content on every route (continuation handles normalized).")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("run", help="measure one local binary")
    run.add_argument("binary", type=Path)
    run.add_argument("-o", "--output", type=Path, required=True)
    run.add_argument("--samples", type=int, default=100)
    run.add_argument("--agents", type=int, default=4)
    run.add_argument("--check-content", action="store_true", help="enforce the pinned content hashes")
    diff = commands.add_parser("compare", help="enforce exact content except verified continuation handles")
    diff.add_argument("baseline", type=Path)
    diff.add_argument("candidate", type=Path)
    args = parser.parse_args()
    if args.command == "compare":
        compare(args)
    else:
        if args.agents < 2 or args.samples < 1:
            parser.error("Specify at least two agents and one sample")
        args.output.parent.mkdir(exist_ok=True, parents=True)
        benchmark(args)


if __name__ == "__main__":
    if sys.argv[1:] == ["mock"]:
        mock_server()
    else:
        main()
