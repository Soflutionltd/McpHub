# Changelog

What changed for users, newest first. Earlier releases are listed on the [releases page](https://github.com/Soflutionltd/McpHub/releases).

## Unreleased

- **Your rules, skills and plugins live in the McpHub folder.** The agents folder is now `~/.McpHub/agents` (still `MCPHUB_AGENTS_DIR` when set), with its update settings, state and logs in `~/.McpHub/agents-state/`. An existing `~/.MemoryPilot/agents` keeps working where it is, until you move it.
- **`McpHub agents move`.** Moves `~/.MemoryPilot/agents` to `~/.McpHub/agents` and rewires your tools to it: skill links, the rules import (the one McpHub added or one you wrote), generated rule copies and the Claude Code plugin marketplace, which keeps its name so your enabled plugins stay enabled and are not reinstalled. A small folder of links stays at the old path for agent sessions already open. `--dry-run` shows the plan, `--json` prints one document, and running it again only redoes the rewiring. It refuses when there is nothing to move, when the destination is not empty, when an update is running, or when the two folders are on different volumes.
- **The daemon keeps your tools in sync.** Once the folder is in the McpHub folder, the daemon wires new skills, rule changes and plugins every two minutes (a pass with nothing to do costs about 0.1 s of CPU and writes nothing), and runs the automatic updates once a day when they are on. Setting `agents.autoSync` (on by default, "Keep tools in sync" in Settings) turns it off. At `~/.MemoryPilot/agents` nothing changes: MemoryPilot still syncs it.
- `McpHub agents auto-update` takes `--json`.
- **Enforced settings: the tools Claude Code is denied.** A new file in the agents folder, `enforced.json`, lists the tools Claude Code must not see (`{"claude": {"deny": ["mcp__example"]}}`), and McpHub keeps them in `permissions.deny` of `~/.claude/settings.json`: on `agents setup`, on every sync, and again if a line disappears. It adds and removes only its own lines and changes nothing else in the file; a line you had written by hand is adopted and never removed; a copy of the file is kept before the first change; a file that is not valid JSON is left alone and reported. Manage the list in the new Enforced settings tab of the dashboard, with `McpHub agents enforced`, `enforced add-deny <rule>` and `enforced remove-deny <rule>` (`--json` supported), or by editing the file. `agents uninstall` removes the lines McpHub added. Applied from `~/.McpHub/agents` only.

## 5.20.0 (2026-12-01)

- **A server you run on this machine learns who calls it.** The folder and the conversation of a call (`_meta`), with the name of the agent app, were sent only to servers McpHub starts itself. A server reached at a loopback address written in digits (`http://127.0.0.1:…`, `http://[::1]:…`) now receives them too: it runs on this machine. A name, `localhost` included, still counts as remote, and remote servers still receive neither.

## 5.19.0 (2026-12-01)

- **`McpHub setup`.** One command finishes an installation: it starts McpHub at login and adds it to Claude Code, Cursor and the Claude desktop app, whichever are installed. It adds one entry to each settings file, keeps a backup next to it, and adds nothing to an app that already runs McpHub. `--dry-run` only shows the changes; `--no-daemon` connects the apps without touching the daemon.
- **Library: the catalogue no longer stays frozen.** The daily update of the MCP Registry catalogue asked for every version of every changed server and saved nothing until the end, so an installation that fell a few days behind never caught up, and recent servers could not be found. It now asks for the latest version of each server only, and downloads the whole catalogue again, resumably, when it is more than three days behind.
- **Documentation.** Installation starts with the Claude desktop app (the `mcphub.mcpb` extension, no terminal), then two commands. The README says where McpHub can and cannot be connected, and who it is useful to. A [short page](https://soflutionltd.github.io/McpHub/) outside GitHub carries the same information.
- A security policy ([SECURITY.md](SECURITY.md)) and this changelog.
