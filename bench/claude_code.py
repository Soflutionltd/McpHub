"""Token use of Claude Code with MCP servers plugged in directly, then behind McpHub.

Runs `claude -p` in fresh sessions and reads the token counts Claude Code reports itself
(`--output-format json`). Four cases: no MCP server (the baseline of your own Claude Code
setup), the servers plugged in directly with Claude Code's tool search (its default), the same
without tool search (as clients that load every tool definition), and McpHub.

    python3 bench/claude_code.py --direct direct.json --hub hub.json --reps 5

`direct.json` and `hub.json` are `--mcp-config` files: the first lists the servers themselves,
the second only McpHub (`{"mcpServers": {"McpHub": {"command": "McpHub", "args": ["client"]}}}`).
Results go to `claude-code-results.json` in the current folder, and a summary is printed.
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import tempfile

# Built-in tools that would answer the task without MCP: the agent must go through a server.
BUILT_IN = ["WebFetch", "WebSearch", "Bash", "Read", "Glob", "Grep", "LS"]
FILES = 7


def run(claude, prompt, config, env, cwd):
    out = subprocess.run(
        [claude, "-p", prompt, "--output-format", "json", "--strict-mcp-config", "--mcp-config", config,
         "--permission-mode", "bypassPermissions", "--disallowedTools", *BUILT_IN],
        capture_output=True, text=True, cwd=cwd, env={**os.environ, **env}, timeout=900,
    )
    data = json.loads(out.stdout)
    usage = data.get("usage") or {}
    return {
        "input": sum(usage.get(key) or 0 for key in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens")),
        "output": usage.get("output_tokens"),
        "turns": data.get("num_turns"),
        "error": data.get("is_error"),
        "result": str(data.get("result")).strip(),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--direct", required=True, help="--mcp-config file with the servers plugged in directly")
    parser.add_argument("--hub", required=True, help="--mcp-config file with McpHub only")
    parser.add_argument("--reps", type=int, default=5)
    parser.add_argument("--claude", default=shutil.which("claude") or "claude", help="Claude Code binary")
    args = parser.parse_args()

    work = tempfile.mkdtemp(prefix="mcphub-bench-")
    sample = os.path.join(work, "sample")
    os.makedirs(sample)
    for index in range(FILES):
        with open(os.path.join(sample, f"note-{index}.txt"), "w") as handle:
            handle.write(f"file {index}\n")
    empty = os.path.join(work, "none.json")
    with open(empty, "w") as handle:
        json.dump({"mcpServers": {}}, handle)

    cases = {
        "no MCP server": (empty, {}),
        "direct, tool search (default)": (os.path.abspath(args.direct), {}),
        "direct, no tool search": (os.path.abspath(args.direct), {"ENABLE_TOOL_SEARCH": "false"}),
        "McpHub": (os.path.abspath(args.hub), {}),
    }
    prompts = {
        "first message": "Reply with the single word: ok",
        "task": f"Use an MCP tool, not a built-in tool, to list the files in the folder {sample}. Reply with only the number of files.",
    }
    rows = []
    for case, (config, env) in cases.items():
        for label, prompt in prompts.items():
            if case == "no MCP server" and label == "task":
                continue
            for attempt in range(args.reps):
                row = {"case": case, "prompt": label, "attempt": attempt, **run(args.claude, prompt, config, env, work)}
                row["success"] = not row["error"] and (label != "task" or row["result"] == str(FILES))
                rows.append(row)
                print(json.dumps(row), flush=True)
    with open("claude-code-results.json", "w") as handle:
        json.dump(rows, handle, indent=1)

    print(f"\n{'case':32} {'prompt':14} {'median input':>13} {'min':>9} {'max':>9} {'turns':>6} {'success':>8}")
    for case in cases:
        for label in prompts:
            picked = [row for row in rows if row["case"] == case and row["prompt"] == label]
            if not picked:
                continue
            inputs = [row["input"] for row in picked]
            print(f"{case:32} {label:14} {statistics.median(inputs):>13,.0f} {min(inputs):>9,} {max(inputs):>9,} "
                  f"{statistics.median(row['turns'] for row in picked):>6} {sum(row['success'] for row in picked):>5}/{len(picked)}")
    shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
