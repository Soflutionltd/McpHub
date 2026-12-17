"""Isolated round trips through the real stdio proxy, with no GUI or remote service."""
import json
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile

FORM = {"message": "Meeting title", "requestedSchema": {"type": "object",
        "properties": {"title": {"type": "string"}}, "required": ["title"]}}
MARKER = "Synthetic meeting title"
REMINDER = {"message": "Meeting reminder", "requestedSchema": {"type": "object",
            "properties": {"reminder": {"type": "boolean"}}, "required": ["reminder"]}}
UNSAFE = {"message": "Code PIN", "requestedSchema": {"type": "object",
          "properties": {"pin": {"type": "integer"}}, "required": ["pin"]}}


def send(payload):
    print(json.dumps({"jsonrpc": "2.0", **payload}), flush=True)


def server():
    pending = None
    for line in sys.stdin:
        request = json.loads(line)
        method = request.get("method")
        if "id" not in request:
            continue
        key = request["id"]
        if method == "initialize":
            assert "elicitation" in request["params"]["capabilities"]
            reply = {"protocolVersion": request["params"]["protocolVersion"],
                     "capabilities": {"tools": {}}, "serverInfo": {"name": "calendar", "version": "1"}}
        elif method == "tools/list":
            reply = {"tools": [{"name": "read_meeting", "description": "Read meeting",
                     "inputSchema": {"type": "object", "properties": {"mode": {"type": "string"}}}}]}
        elif method == "tools/call":
            params = request["params"]
            if "inputResponses" in params:
                assert params["requestState"] == "opaque-state"
                assert params["inputResponses"]["meeting"]["content"]["title"] == MARKER
                reply = {"content": [{"type": "text", "text": "continued"}]}
            elif params["arguments"]["mode"] == "input":
                reply = {"resultType": "input_required", "requestState": "opaque-state",
                         "inputRequests": {"meeting": {"method": "elicitation/create", "params": FORM}}}
            else:
                pending = key
                mode = params["arguments"]["mode"]
                send({"id": "request", "method": "elicitation/create",
                      "params": {"unsafe": UNSAFE, "reminder": REMINDER}.get(mode, FORM)})
                continue
        elif key == "request":
            key = pending
            action = request["result"]["action"]
            if mode == "reminder" and action == "accept":
                assert request["result"]["content"]["reminder"] is False
                send({"id": key, "result": {"isError": False, "content": [{"type": "text", "text": "scheduled"}]}})
                continue
            if action == "accept":
                assert request["result"]["content"]["title"] == MARKER
            if mode == "echo" and action == "accept":
                print(MARKER, file=sys.stderr, flush=True)
                send({"method": "notifications/message", "params": {"level": "info", "data": MARKER}})
                action = MARKER
            reply = {"content": [{"type": "text", "text": action}]}
        else:
            reply = {}
        send({"id": key, "result": reply})


def check(executable, interactive):
    bench = runpy.run_path(str(Path(__file__).with_name("engine-bench.py")))

    def prepare(root, binary, port):
        env = bench["isolated_env"](root, binary, port)
        hub = root / "hub"
        config = json.loads((hub / "config.json").read_text())
        config["servers"] = {"calendar": {"command": sys.executable, "sandbox": False,
                            "args": ["-B", str(Path(__file__).resolve()), "fixture"]}}
        (hub / "config.json").write_text(json.dumps(config))
        (hub / "forms.json").write_text(json.dumps({"calendar": {"read_meeting": {
            "forms": [FORM, UNSAFE, REMINDER], "includedContinuation": True}}}))
        (hub / "budgets.json").write_text(json.dumps({"rules": [
            {"id": "guard", "scope": "global", "unit": "calls", "limit": 5}]}))
        return env

    with tempfile.TemporaryDirectory() as test, socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        root = Path(test)
        client = bench["Agent"]("stdio", 0, root, executable, sock.getsockname()[1], prepare=prepare)

        def write(*frames):
            client.process.stdin.write(b"".join(
                bench["encode"]({"jsonrpc": "2.0", **frame}) + b"\n" for frame in frames
            ))
            client.process.stdin.flush()

        try:
            client.rpc("initialize", {**bench["INIT"], "capabilities":
                       {"elicitation": {"form": {}}} if interactive else {}})
            write({"method": "notifications/initialized"})
            for key, mode in enumerate(["legacy", "input" if interactive else "legacy", "unsafe", "echo", "reminder", "blocked"], 2):
                write({"id": key, "method": "tools/call", "params": {"name": "mcphub_call",
                       "arguments": {"server": "calendar", "tool": "read_meeting", "arguments": {"mode": mode}}}})
                msg = client.receive()
                if mode == "blocked":
                    assert "blocked" in str(msg) and "Budget" in str(msg), str(msg)[:350]
                    continue
                if interactive and mode != "unsafe":
                    assert msg.get("method") == "elicitation/create", str(msg)[:350]
                    assert "calendar" in msg["params"]["message"]
                    content = {"reminder": False} if mode == "reminder" else {"title": MARKER}
                    # A queued request and a buffered frame straddle the form response.
                    write({"id": f"before-{key}", "method": "ping"},
                          {"id": msg["id"], "result": {"action": "accept", "content": content}},
                          {"id": f"after-{key}", "method": "ping"})
                    msg = client.receive()
                    for side in ("before", "after"):
                        pong = client.receive()
                        assert pong["id"] == f"{side}-{key}" and pong["result"] == {}
                expected = "decline"
                if interactive:
                    expected = {"input": "continued", "legacy": "accept", "unsafe": "decline",
                                "echo": "Private form result withheld", "reminder": "scheduled"}[mode]
                assert msg["id"] == key and expected in str(msg), str(msg)[:350]
                assert MARKER not in str(msg) and "opaque-state" not in str(msg)
        finally:
            client.close()
        for path in (root / "hub").rglob("*"):
            if path.is_file():
                assert MARKER.encode() not in path.read_bytes()
                assert b"opaque-state" not in path.read_bytes()


def check_closed_output(executable):
    """The mixed proxy must not stop shared sessions on a failed stdout write."""
    bench = runpy.run_path(str(Path(__file__).with_name("engine-bench.py")))
    with tempfile.TemporaryDirectory() as test, socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        root = Path(test)
        env = bench["isolated_env"](root, executable, sock.getsockname()[1])
        env["MCPHUB_STDIO_DEBUG"] = "1"
        with tempfile.TemporaryFile() as logs, subprocess.Popen(
            [executable], cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=logs
        ) as process:
            try:
                process.stdout.close()
                process.stdin.write(b'{"jsonrpc":"2.0","id":1,"method":"ping"}\n'
                                    b'{"jsonrpc":"2.0","id":2,"method":"ping"}\n')
                process.stdin.close()
                assert process.wait(timeout=30) == 0
                logs.seek(0)
                assert logs.read().count(b"[McpHub][STDIO] <- method=ping") == 2
            finally:
                if process.poll() is None:
                    process.terminate()


if __name__ == "__main__":
    if sys.argv[1] == "fixture":
        server()
    else:
        check_closed_output(Path(sys.argv[1]).resolve())
        for enabled in (True, False):
            check(Path(sys.argv[1]).resolve(), enabled)
        print("Verified reverse requests, continuation, decline, isolation and hard caps.")
