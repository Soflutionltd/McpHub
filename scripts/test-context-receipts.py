"""Exercise native context delivery offline with a mock status endpoint."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading


class Status(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{}')

    def log_message(self, *_):
        pass


def run(client, port):
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory() as tmp:
        hub = Path(tmp) / ".McpHub"
        folder = hub / "agents/skills/fixture"
        folder.mkdir(parents=True)
        (folder / "SKILL.md").write_text("---\nname: fixture\ndescription: Test\n---\nTest")
        (hub / "config.json").write_text('{"servers":{}}')
        (hub / "auth-token").write_text("mcphub_" + "1" * 64)
        env = dict(PATH="/usr/bin:/bin", HOME=tmp, MCPHUB_HOME=str(hub),
                   MCPHUB_PORT=str(port), MCPHUB_BINARY="/usr/bin/false",
                   MCPHUB_TELEMETRY="0", MCPHUB_AUTO_UPDATE="0")
        with subprocess.Popen([binary, "client"], env=env, cwd=tmp, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as proc:
            seq = 0

            def rpc(method, params, notify=False):
                nonlocal seq
                seq += 1
                msg = dict(jsonrpc="2.0", method=method, params=params)
                if not notify:
                    msg["id"] = seq
                print(json.dumps(msg), file=proc.stdin, flush=True)
                if not notify:
                    for line in proc.stdout:
                        response = json.loads(line)
                        if response.get("id") == seq:
                            return response["result"]
                    raise RuntimeError("client closed")

            info = dict(name=client, version="1")
            init = rpc("initialize", dict(protocolVersion="2025-06-18", capabilities={}, clientInfo=info))
            assert init["instructions"]
            rpc("notifications/initialized", {}, True)

            def bootstrap(meta):
                result = rpc("tools/call", dict(name="mcphub_bootstrap", arguments={"working_dir": tmp},
                                               _meta=meta))
                assert not result.get("isError"), result
                return json.loads(result["content"][0]["text"])

            first = bootstrap({})
            if client == "claude-code":
                assert "skills" not in first
            else:
                notice = first["skills"]
                digest = hashlib.sha256(notice.encode()).hexdigest()
                meta = {"io.modelcontextprotocol/clientInfo": info,
                        "com.soflution.mcphub/contextReceipt": {"rules": True, "skills": True,
                            "guards": True, "skillNoticeSha256": digest}}
                assert bootstrap(meta)["skills"] == notice
                meta["com.soflution.mcphub/conversationId"] = "demo"
                assert "skills" not in bootstrap(meta)
                meta["com.soflution.mcphub/contextReceipt"] = {"skillNoticeSha256": "0"*64}
                assert bootstrap(meta)["skills"] == notice
            proc.stdin.close()
            assert proc.wait(timeout=10) == 0
        usage = json.loads((hub / "client-usage-stats.json").read_text())
        events = next(iter(usage["byDay"].values()))["context"]
        signals = events["claude" if client == "claude-code" else client]
        assert signals["instructions"] == signals["skillSkipped"] == 1
        if client != "claude-code":
            assert signals["rules"] == signals["skills"] == signals["guards"] == 1
        print(client, signals)


with ThreadingHTTPServer(("127.0.0.1", 0), Status) as http:
    threading.Thread(target=http.serve_forever, daemon=True).start()
    try:
        for name in ("cursor", "codex", "claude-code"):
            run(name, http.server_port)
    finally:
        http.shutdown()
