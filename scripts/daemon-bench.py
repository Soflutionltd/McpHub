"""Benchmark the loopback daemon with an isolated home and four synthetic MCP clients."""
import contextlib
import http.client
import json
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile
import time

bench = runpy.run_path(str(Path(__file__).with_name("engine-bench.py")))


def shared(binary):
    with tempfile.TemporaryDirectory() as test:
        root = Path(test)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        env = bench["isolated_env"](root, binary, port)
        env["MCPHUB_DAEMON_URL"] = f"http://127.0.0.1:{port}"
        with tempfile.TemporaryFile() as logs:
            daemon = subprocess.Popen([binary, "serve"], cwd=root, env=env, stdin=subprocess.DEVNULL,
                                      stdout=subprocess.DEVNULL, stderr=logs)
            try:
                deadline = time.monotonic() + 30
                while True:
                    if daemon.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError("Isolated daemon unavailable")
                    try:
                        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=2)) as probe:
                            probe.request("GET", "/api/servers")
                            if probe.getresponse().status != 401:
                                raise RuntimeError("The dashboard did not enforce authentication")
                            if (root / "hub" / "auth-token").is_file() and (root / "hub" / "schema-cache.json").is_file():
                                break
                            time.sleep(0.1)
                    except OSError:
                        time.sleep(0.1)
                with contextlib.ExitStack() as stack:
                    clients = []
                    for index in range(4):
                        client = bench["Agent"]("client", index, root, binary, port, prepare=lambda *_: env)
                        stack.callback(client.close)
                        client.ready()
                        clients.append(client)
                    metrics = {}
                    timings, throughput = bench["concurrent_calls"](clients, 100)
                    bench["percentiles"](metrics, "parallel", timings)
                    metrics["calls_per_second"] = round(throughput, 2)
            finally:
                daemon.terminate()
                daemon.wait(timeout=30)
            logs.seek(0)
            connections = logs.read().count(b"[McpHub][SSE] Client connected:")
            if connections < 4:
                raise RuntimeError(f"Only {connections} verified SSE connections")
            return metrics


if __name__ == "__main__":
    for executable in sys.argv[1:]:
        print(json.dumps(shared(Path(executable).resolve())), flush=True)
