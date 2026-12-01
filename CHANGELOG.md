# Changelog

What changed for users, newest first. Earlier releases are listed on the [releases page](https://github.com/Soflutionltd/McpHub/releases).

## 5.20.0 (2026-12-01)

- **A server you run on this machine learns who calls it.** The folder and the conversation of a call (`_meta`), with the name of the agent app, were sent only to servers McpHub starts itself. A server reached at a loopback address written in digits (`http://127.0.0.1:…`, `http://[::1]:…`) now receives them too: it runs on this machine. A name, `localhost` included, still counts as remote, and remote servers still receive neither.

## 5.19.0 (2026-12-01)

- **`McpHub setup`.** One command finishes an installation: it starts McpHub at login and adds it to Claude Code, Cursor and the Claude desktop app, whichever are installed. It adds one entry to each settings file, keeps a backup next to it, and adds nothing to an app that already runs McpHub. `--dry-run` only shows the changes; `--no-daemon` connects the apps without touching the daemon.
- **Library: the catalogue no longer stays frozen.** The daily update of the MCP Registry catalogue asked for every version of every changed server and saved nothing until the end, so an installation that fell a few days behind never caught up, and recent servers could not be found. It now asks for the latest version of each server only, and downloads the whole catalogue again, resumably, when it is more than three days behind.
- **Documentation.** Installation starts with the Claude desktop app (the `mcphub.mcpb` extension, no terminal), then two commands. The README says where McpHub can and cannot be connected, and who it is useful to. A [short page](https://soflutionltd.github.io/McpHub/) outside GitHub carries the same information.
- A security policy ([SECURITY.md](SECURITY.md)) and this changelog.
