"""Stand-in MCP server in stdio: announces the tools a public server announced (catalog.json)
and answers every call without doing anything. No dependency.

Usage: python3 replay_server.py <server name in catalog.json>
"""

import json
import sys
from pathlib import Path

CATALOG = Path(__file__).resolve().parent / "catalog.json"


def main() -> None:
    name = sys.argv[1]
    tools = json.loads(CATALOG.read_text())["servers"][name]["tools"]
    for line in sys.stdin:
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if "id" not in message:
            continue
        method = message.get("method")
        if method == "initialize":
            result = {
                "protocolVersion": message.get("params", {}).get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": name, "version": "replay"},
            }
        elif method == "tools/list":
            result = {"tools": tools}
        elif method == "ping":
            result = {}
        elif method == "tools/call":
            tool = message.get("params", {}).get("name")
            result = {"content": [{"type": "text", "text": f"replayed {name}/{tool}"}]}
        else:
            reply = {"jsonrpc": "2.0", "id": message["id"],
                     "error": {"code": -32601, "message": f"Method not found: {method}"}}
            sys.stdout.write(json.dumps(reply) + "\n")
            sys.stdout.flush()
            continue
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
