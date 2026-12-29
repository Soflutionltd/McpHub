<p align="center">
  <a href="#downloads"><img src="docs/assets/mcphub-banner.png" alt="McpHub. More tools. Fewer tokens. One local MCP gateway for all your AI apps." width="100%"/></a>
</p>

<p align="center">
  <strong>Connect your MCP servers once. Use them across Claude Code, Cursor, Claude Desktop, VS Code and Windsurf.</strong><br/>
  The native Rust client gives your agent seven tools to search the catalog, run calls and bring back just the results it needs.
</p>

<div align="center">

### Downloads

[**Claude Desktop**](https://github.com/Soflutionltd/McpHub/releases/latest/download/mcphub.mcpb) &nbsp; · &nbsp; [**macOS**](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-macos-universal.tar.gz) &nbsp; · &nbsp; [**Windows x64**](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-windows-amd64.zip) &nbsp; · &nbsp; [**Linux x64**](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-linux-amd64.tar.gz) &nbsp; · &nbsp; [**Linux ARM64**](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-linux-arm64.tar.gz)

[Setup guide](#-install) &nbsp; · &nbsp; [Dashboard](#-dashboard) &nbsp; · &nbsp; [Benchmarks](#token-savings) &nbsp; · &nbsp; [Release notes](https://github.com/Soflutionltd/McpHub/releases/latest) &nbsp; · &nbsp; [MIT license](LICENSE)

</div>

## What changes for your agent

Ask for the five most recent open issues. McpHub finds the right tool, calls it and can return just five titles and links. Your agent doesn't need the full GitHub catalog or every field of every issue in its context.

<table>
  <tr>
    <td align="center" width="33%"><h2>90.5%</h2><strong>less MCP overhead</strong><br/><sub>10,013 to 953 extra input tokens on the first message</sub></td>
    <td align="center" width="34%"><h2>12.5%</h2><strong>fewer input tokens</strong><br/><sub>219,547 to 192,181 across a complete folder listing task</sub></td>
    <td align="center" width="33%"><h2>60/60</h2><strong>right server first</strong><br/><sub>46/60 with direct connections in a separate routing test</sub></td>
  </tr>
</table>

Measured in Claude Code with tool search enabled. The [token benchmark](#token-savings) compares medians across five sessions per setup. The [routing benchmark](#does-the-agent-reach-the-right-server) checks the first server chosen, not task completion.

### Inside the next release

The shared Rust engine now reuses live tool catalogs and can free memory by stopping idle servers under pressure. Your editor setup stays the same.

These changes are in development, **not in the [v5.23.0 downloads](https://github.com/Soflutionltd/McpHub/releases/tag/v5.23.0)**. [Read all upcoming changes](CHANGELOG.md#unreleased).

- **Ask a follow-up without repeating the call.** Filter, sort or group up to [10,000 rows](#private-results-and-bounded-local-processing) from a complete stored JSON result. For example, count failed jobs by region without downloading the log again.
- **Keep projects separate.** The shared service rechecks workspace rules, including access to saved jobs, prompts and resources. Private result references expire.
- **Avoid duplicate reads.** Opt in to combining identical, simultaneous reads of stateless tools when the project, session and permissions match. Each request still gets its own permission check and audit entry.
- **Pick up updates between calls.** On macOS and Linux, an idle native client can restart on the new binary without closing the conversation. Local in-memory results do not survive the restart.

**Measured on Apple Silicon with 128 test tools:** the native client sent **7,668 bytes** of instructions and tool definitions at startup, compared with **17,939 bytes** directly (57.3% less). This [offline benchmark](docs/engine-bench.md) measures bytes, not tokens or end-to-end speed.

---

### Documentation

<p align="center">
  <a href="#-install">Install</a> ·
  <a href="#-connect-your-editor">Connect your editor</a> ·
  <a href="#-how-it-works">How it works</a> ·
  <a href="#-code-mode">Code mode</a> ·
  <a href="#%EF%B8%8F-security">Security</a> ·
  <a href="#-remote-access-gemini-claudeai-chatgpt">Remote access</a> ·
  <a href="#-dashboard">Dashboard</a> ·
  <a href="#-library">Library</a> ·
  <a href="#-linux-servers-and-sync">Linux and sync</a> ·
  <a href="#%EF%B8%8F-configuration">Configuration</a> ·
  <a href="#-faq">FAQ</a>
</p>

---

<details>
<summary><strong>Is McpHub right for my setup?</strong></summary>

- **Yes, if you use several MCP servers**, or the same ones in more than one app (Claude Code and Cursor, say): McpHub starts each server once for all of them, lets you move their secrets out of your settings files into the system keychain, runs them in a sandbox and records every call.
- **Probably not, if you only use the connectors built into Claude** (Gmail, Google Drive, Canva…). Those keep working exactly as before, with or without McpHub: it neither replaces nor improves them. On its own, McpHub adds no capability.
- **Local by default.** Hosted assistants cannot connect to localhost. For supported web connectors, see [remote access](#-remote-access-gemini-claudeai-chatgpt).

| | Each server wired into each editor | **Through McpHub** |
|---|---|---|
| Tool discovery | depends on the editor and its search settings | [Seven native client tools](#the-client-of-each-conversation), individual server schemas on demand |
| Server processes | one copy per editor | **one shared copy** |
| Secrets | plain text in every editor config | **macOS Keychain**, `${NAME}` references |
| A server silently changes a tool | nobody notices | **quarantined** until you approve |
| A malicious npm server reads `~/.ssh` | it can | **blocked by the macOS sandbox** |
| Remote servers with OAuth | one `mcp-remote` process each, tokens in plain files | **native HTTP**, tokens in the Keychain, auto refresh |
| Who called what | unknown | **audit log** with redacted arguments |
| Finding a new server | search GitHub, copy a JSON snippet, paste a token | **Library** of the official MCP Registry: trust score, one-click add, secrets straight to the Keychain |
| Your agent needs a tool you lack | you install it by hand | the agent **installs it itself** from the registry, sandboxed, if it is trusted enough |
| A second machine, a Linux server | redo everything, copy tokens around | **same binary**, bubblewrap sandbox, **encrypted sync** of servers and secrets |

</details>

---

## 🚀 Install

Install McpHub on the computer running your MCP servers. For a hosted assistant such as claude.ai, set up [remote access](#-remote-access-gemini-claudeai-chatgpt) separately.

### The Claude desktop app, without a terminal

1. Download [`mcphub.mcpb`](https://github.com/Soflutionltd/McpHub/releases/latest/download/mcphub.mcpb) (macOS, Windows and Linux in one file).
2. Double-click it, or drag it onto the Claude window, or open **Settings > Extensions > Advanced settings > Install Extension…** and choose the file. Claude shows what the extension is; click **Install**.
3. McpHub is now listed with your connectors. In a new conversation, ask for the servers you want, by name:

> Search the McpHub library for MemoryPilot and install it.

Claude finds the server in the official MCP Registry and installs it sandboxed, when its trust score is high enough ([Library](#-library)). A server that needs a token is added from the dashboard, where you type the secret yourself: Claude never sees it.

### Claude Code, Cursor and the rest, in two commands

```bash
curl -fsSL https://raw.githubusercontent.com/Soflutionltd/McpHub/main/get.sh | bash
~/.local/bin/McpHub setup
```

On macOS and Linux (on Windows, use the extension above or the archive of a [release](https://github.com/Soflutionltd/McpHub/releases/latest)). The first line downloads the latest binary for your machine (signed universal binary on macOS, x64 or arm64 on Linux), verifies its SHA-256 checksum and installs it to `~/.local/bin/McpHub`. `McpHub setup` then starts the daemon at login (LaunchAgent on macOS, systemd --user on Linux) and adds McpHub to Claude Code, Cursor and the Claude desktop app, whichever are installed. It adds one entry to each app's own MCP settings, changes nothing else in the file, keeps a backup next to it, and adds nothing to an app that already runs McpHub. A settings file it cannot read as JSON (comments, say) is reported and left untouched. `McpHub setup --dry-run` only shows what it would do. Restart the apps, then:

```bash
McpHub dashboard  # Library tab: add servers from the official MCP Registry (or ask your agent)
```

### Ask your agent to install it

An agent with a terminal (Claude Code, Cursor) can do all of the above. Tell it:

> Install McpHub from https://github.com/Soflutionltd/McpHub: run its get.sh, then `McpHub setup`.

<details>
<summary><b>Where it can be installed, and by whom</b></summary>

| Where the assistant runs | Can McpHub be connected? | Who installs it |
|---|---|---|
| Claude Code, Cursor or another agent with a terminal on your computer | Yes | The agent, with the two commands above, or you |
| The Claude desktop app | Yes | You, with the extension: an assistant without a terminal cannot install software |
| Hosted assistants with custom connector support | Not via localhost | You enable [remote access](#-remote-access-gemini-claudeai-chatgpt) on the host and authorize the connector |

Once connected, an agent adds servers through McpHub itself (`mcphub_call` with `server: "mcphub"`, tools `registry_search`, `registry_info`, `registry_install`). By default an install is refused when the server's trust score is below 60, and an agent can never supply a secret: you add such a server in the dashboard. The score rule is yours to change, and agent installs can be turned off entirely, in [`settings.registry`](#-library).

</details>

<details>
<summary><b>Manual download</b></summary>

1. Download [`McpHub-macos-universal.tar.gz`](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-macos-universal.tar.gz) and its [checksum](https://github.com/Soflutionltd/McpHub/releases/latest/download/McpHub-macos-universal.tar.gz.sha256).
2. `shasum -a 256 -c McpHub-macos-universal.tar.gz.sha256`
3. `tar -xzf McpHub-macos-universal.tar.gz && install -m 755 McpHub ~/.local/bin/McpHub`
4. Downloaded through a browser? Clear the quarantine flag: `xattr -d com.apple.quarantine ~/.local/bin/McpHub`

Linux (amd64, arm64) and Windows (amd64) archives are attached to [every release](https://github.com/Soflutionltd/McpHub/releases/latest) too. On Linux the sandbox uses bubblewrap and secrets live in `~/.McpHub/secrets.env` (mode 600, hidden from sandboxed servers), see [Linux servers and sync](#-linux-servers-and-sync). Windows has no sandbox.

</details>

<details>
<summary><b>Build from source</b></summary>

```bash
git clone https://github.com/Soflutionltd/McpHub.git
cd McpHub
make install      # macOS maintainer build, sign, notarize, verify, then install
```

On macOS, use the prebuilt release for normal installation. Maintainer builds require Python 3, Xcode tools, the Soflution Developer ID Application identity and an authorized Apple notary account. Set `MCPHUB_NOTARY_PROFILE` to an existing notarytool profile or use a private, local `~/.McpHub/notary.json` containing only `team`, `keyId` and `issuer` identifiers. The Apple tools use the existing key reference under `~/.appstoreconnect/private_keys`. Never commit credentials.

`make build` creates a signed executable in Cargo's `<target-directory>/<macOS-target>/notarized/McpHub`. The build submits only the executable in a ZIP, verifies Apple's acceptance against that archive, then checks the ticket for the executable. `make install`, `make dev` and `install.sh` use the same checks before replacing the installed binary atomically. If the notary service times out, check submission history before retrying. No ad hoc signing fallback. Raw Cargo commands are development builds only and do not submit anything to Apple. Linux and Windows build from source with `cargo build --release`.

</details>

### 🔄 Updates

Once the daemon runs (`McpHub install`), McpHub keeps itself up to date. Editors connected by URL (Cursor, Claude Code, VS Code, Windsurf) need nothing: they talk to the updated daemon.

- **Signed.** Every release publishes `latest.json` (version and SHA-256 of each file) signed with minisign; the public key is compiled into McpHub. On macOS the new binary must also carry Soflution's Developer ID signature. Anything else is refused.
- **Gradual.** A new version reaches 10% of installations on day one, everyone after 24 hours. The daemon checks at start-up, then every 6 hours. The update check only downloads from GitHub; the rollout bucket is drawn from a random local id that never leaves your machine.
- **Never in the middle of a call.** The new binary is installed next to the old one; each daemon switches over as soon as no request is in flight (editors reconnect by themselves). If the new version fails to start three times, the previous one is restored and that version is skipped.
- **Your choice.** `"settings": { "autoUpdate": false }` turns it off; `McpHub update` installs the latest release right away, `McpHub update --check` only reports it. Development builds and named instances never update themselves (the main instance updates the shared binary).
- **Claude Desktop extension.** `mcphub.mcpb` uses the installed McpHub when there is one, so it follows the same updates; otherwise it runs the binary it ships with.
- **Windows.** The binary is replaced in place and used from the next session start.

---

## 🔌 Connect your editor

`McpHub setup` connects Claude Code, Cursor and the Claude desktop app for you ([Install](#-install)). To do it by hand, or for another editor: the daemon listens on `http://127.0.0.1:24680`, and your token is in `~/.McpHub/auth-token`.

<details open>
<summary><b>Cursor</b>, <code>~/.cursor/mcp.json</code></summary>

```json
{
  "mcpServers": {
    "McpHub": {
      "url": "http://127.0.0.1:24680/mcp",
      "headers": { "Authorization": "Bearer <your-token>" }
    }
  }
}
```

</details>

<details>
<summary><b>Claude Code</b></summary>

```bash
claude mcp add --scope user --transport http mcphub http://127.0.0.1:24680/mcp \
  --header "Authorization: Bearer $(cat ~/.McpHub/auth-token)"
```

</details>

<details>
<summary><b>Claude Desktop</b>, <code>claude_desktop_config.json</code></summary>

The extension (`mcphub.mcpb`, see [Install](#-install)) or `McpHub setup` does this for you. By hand:

```json
{
  "mcpServers": {
    "McpHub": { "command": "/Users/you/.local/bin/McpHub", "args": ["stdio"] }
  }
}
```

</details>

<details>
<summary><b>VS Code</b>, <code>.vscode/mcp.json</code></summary>

```json
{
  "servers": {
    "mcphub": {
      "type": "http",
      "url": "http://127.0.0.1:24680/mcp",
      "headers": { "Authorization": "Bearer <your-token>" }
    }
  }
}
```

</details>

<details>
<summary><b>Windsurf and other SSE clients</b></summary>

Use `http://127.0.0.1:24680/sse` with the same `Authorization` header.

</details>

**One profile per client.** Give each editor its own view: `http://127.0.0.1:24680/mcp/cursor` only shows what the `cursor` profile allows (see [Profiles](#profiles-per-client)).

### The client of each conversation

`McpHub client` is the MCP server each agent conversation starts. It is built into the `McpHub` binary (Rust, one thread): no Node, no file to install or keep in step with the daemon. It talks to the running daemon (SSE, token from `~/.McpHub/auth-token`), reconnects by itself when the daemon restarts, and falls back to `McpHub stdio` when no daemon answers.

What one conversation costs, measured on a Mac (Apple Silicon) on 2026-12-05, same daemon, same calls, against the Node client it replaced in 5.22:

| Per conversation | Node client (5.21) | **Native client (5.22)** |
|---|---|---|
| Memory (RSS) | 55 MB idle, 193 MB after its first calls | **14 MB** |
| 15 conversations open | 2,096 MB | **103 MB** |
| Start (`initialize`) | 519 to 852 ms | **37 to 63 ms** |
| Tool list (`tools/list`) | 30 to 227 ms | **1 to 14 ms** |
| Tool list size | 9,607 characters | **8,737 characters** |
| `mcphub_search`, `mcphub_call` | same results, same time: the daemon and the servers set the pace | same |

The answers are the same, byte for byte on the shared test suites (`client/test-*.js` drive the binary as an agent does). The binary grows by 1.5 MB.

It exposes seven tools:

- `mcphub_bootstrap`: call once per conversation. Resolves the project from the workspace, returns its aliases and allowed servers, and recalls compact context from your memory server, also for folders without a project entry: [MemoryPilot](https://github.com/Soflutionltd/MemoryPilot) when the hub has it, any other server with [`settings.memory`](#memory-server-for-mcphub_bootstrap), and nothing when there is none.
- `mcphub_search`, `mcphub_call`: same as the daemon, plus suggestions on a misspelled tool or server, and the tool's one-line signature joined to an argument error (unknown argument, wrong type, missing field); `tool` may be written `server.tool` when `server` is left out. The `mcphub_call` description and the server instructions carry the [routing table](#telling-agents-what-a-server-is-for): the connected servers and what each is for.
- `mcphub_batch`: up to 20 independent calls in one round-trip. A JSON result is embedded as JSON (not as an escaped string), with a `notes` array when it was shaped. Each call has its own delay, 80% of the waiting-answer delay (40 s by default, `MCPHUB_ANSWER_BEFORE_MS` × 0.8): a call still running then comes back as `{ id, ok: false, status: "pending", handle, message }` while the others return their result, and it goes on in the background. Read its result once with `mcphub_call`, server `mcphub`, tool `call_result`, arguments `{ "handle": ... }`: it holds the same entry the batch would have returned (`id`, `ok`, `status`, then `result` or `error`, and `notes` or `confirmation_token` when there are some), and comes back as an error when the call did not succeed. The client keeps 20 handles, shared with `mcphub_call`: past that, the oldest finished results that were never read are dropped first. Do not send the call again: it may already have had its effect.
- Lighter results, on `mcphub_call` and on each call of `mcphub_batch`: a successful JSON result comes back compact, without its `null` and empty-string fields (empty arrays stay). `fields` keeps only the listed keys of each row, `max_rows` keeps the first rows (rows are the root array, or an array of objects held by a root key), `max_chars` cuts the text (default 60000, or `MCPHUB_RESULT_MAX_CHARS`), and `format: "toon"` writes the JSON as [TOON](https://github.com/toon-format/toon) (each list of rows as one header line plus one line per row), `format: "csv"` writes a plain list of rows as one header line and one line per row (the most compact when rows are flat), and `raw: true` returns the child result untouched. A text result loses its terminal noise: colour codes, progress bars redrawn in place, and a line of twenty characters or more repeated five times or more in a row is kept once with its count; anything else comes back as it was, short repeated lines and JSON that McpHub does not rewrite included. A cut result says how to go on without reading it all: `mcphub_call` with server `mcphub`, tool `search_result`, arguments `{ handle, query, context, max_matches }` returns only the passages that hold the words, each with its position, and tool `read_result`, arguments `{ handle, offset, length }` reads on from a position; the client keeps the last 16 cut results in memory. A result holding a number of 16 digits or more, or an exponent, is never rewritten. Errors and confirmation requests are never touched. Agents are told about `fields` and `max_rows` three ways: the server instructions sent at startup, the `mcphub_call` description, and a one-line reminder appended to a list result of 8000 characters or more that used neither.
- `mcphub_run`: the daemon's code mode. A script chains several tool calls in the sandbox and only its final value comes back. The project rules (`allowedServers`, owned servers, the pinned arguments, the arguments of an alias the project leaves out) are handed to the daemon, which applies them to every `mcp.call`; a daemon too old to do so is never given a script from a folder that has rules.
- `mcphub_status`, `mcphub_savings`: server health and an honest context-size comparison. `mcphub_status` leaves out disabled servers (no tools, nothing to report) and the hub settings, and says how many it left out; `all: true` returns them, and a disabled server asked for with `server` is always shown. `mcphub_savings` also counts code mode: scripts run, tool calls made inside them, round trips saved. It lists each server with its calls and the result bytes it sent to the agent, heaviest first.

It can also serve your agent skills over MCP ([skills extension](https://modelcontextprotocol.io/extensions/skills/overview), protocol revision 2026-07-28): Claude Code 2.1.331 or later then lists them as `McpHub:<skill>`, named after the server entry in its config, without any link on disk. It is off by default, because a skill already linked in `~/.claude/skills` would appear twice. Turn it on in the dashboard (Settings, "Serve skills over MCP") or with `"agents": { "serveSkills": true }` under `settings` in `~/.McpHub/config.json` (or `MCPHUB_SERVE_SKILLS=1` in the entry's `env`), then restart the agent's MCP server. The skills come from `skills/` (yours) then `vendor/` (third-party) of the [agents folder](#your-rules-skills-and-plugins) (`~/.McpHub/agents`, or `MCPHUB_AGENTS_DIR`), 100 at most, yours first. A skill whose name is outside the Agent Skills rules (lowercase letters, digits and single hyphens), or that holds more than 512 files or 16 MiB, is skipped; `skill.source.json`, where McpHub records the origin of a third-party skill, is never served. A skill left out or skipped is named on the client's stderr. Plugin skills are not served: a plugin installs in the agent itself.

An app that reads no skills folder, like the Claude desktop app, gets your skills another way, with no setting to turn on and no tool added to its list: its agent asks McpHub for them.

```text
mcphub_call  server=mcphub  tool=skills_list
mcphub_call  server=mcphub  tool=skill_read  arguments={"name": "deploy"}
mcphub_call  server=mcphub  tool=skill_read  arguments={"name": "deploy", "file": "references/steps.md"}
```

- `skills_list` returns the name, the description (cut at 300 characters) and the origin of each skill of the agents folder: yours, third-party ones, and the skills of your plugins (as `<plugin>:<skill>`). `skill_read` returns a skill's `SKILL.md` and the list of its other files, or one of those files. A file over 256 KB, a path that leaves the skill folder (a link included), a hidden file or folder (`.git`) and `skill.source.json` are refused. A long answer is cut and read on with its handle, like any other result.
- **Who is told.** When a conversation starts, McpHub adds one line to its instructions (and to the answer of `mcphub_bootstrap`): how many skills there are and how to list and read them, never their names. The Claude desktop app does not show a server's instructions to its model, only its tools, so the bundled client also adds one sentence (216 characters) to the description of `mcphub_call`, the tool that lists and reads them. Only an app that did not receive your skills on disk gets either: the Claude desktop app, an unknown app, a tool you have not connected. Claude Code, Cursor and the other [connected tools](#your-rules-skills-and-plugins) are not told, since they already load your skills: their tool descriptions are unchanged, to the byte. The app is recognised by the name it gives when it connects. An agent connected to the daemon without the bundled client gets the line in the instructions only.
- **Found by name.** For those same apps, `mcphub_search` returns a skill when the query names it or matches its description, with the call that reads it: `{"server": "mcphub", "tool": "skill_read", "arguments": {"name": "demo:demo"}, ...}`. Skills are ranked among the tools with the same scoring, three at most per search; a skill is kept only if the query holds every word of its name or the skill holds at least half the words of the query. A connected tool gets none, since it would see each skill twice. A search for "skill" still returns the two operations themselves, for every app.
- **A name that is almost right.** `skill_read` with a name no skill has (a typo, another case, a longer or shorter name, the wrong plugin) answers with the close names in `did_you_mean` and reads nothing; the bare name of a plugin skill (`demo` for `demo:demo`) reads it when only one plugin has it, and the answer gives the full name.
- **Not automatic.** In a connected tool a skill loads by itself when a task matches its description. Here the agent has to ask: it searches or reads the list, then reads the skill.
- **Same guards as the other internal tools**: a rule with `"server": "mcphub"` in `settings.permissions` can deny or confirm them, a [profile](#profiles-per-client) can exclude them, a project that restricts its servers must allow `mcphub`, and from the folder of a client account they are refused unless `mcphub` is in its `sharedServers`. Every call is written to the audit log (`skills/<tool>`). The line itself is not filtered by these guards in the bundled client, nor by the client account of the folder: it only gives the number of skills and how to ask.

Per-project policy lives in `~/.McpHub/projects.json` (or the path in `MCPHUB_PROJECTS`), see [`client/projects.example.json`](client/projects.example.json). For a workspace listed there, only its `allowedServers` are reachable (`["*"]` opens every server and keeps the pinned arguments). Without the file there is no policy; an unreadable file is an error, never silently ignored.

A project can pin any argument of any server with `pinnedArgs`:

```json
"demo": {
  "workspaces": ["/Users/you/Code/demo"],
  "allowedServers": ["*"],
  "pinnedArgs": {
    "weather": { "region": "eu", "units": 2 },
    "task-board": { "board_id": "b-1" }
  }
}
```

- From that workspace, a call to `weather` whose `region` is not `"eu"` is refused, with the expected value and the line of `projects.json` it comes from. The same check runs in `mcphub_call`, in each call of `mcphub_batch` and, applied by the daemon, in every `mcp.call` of an `mcphub_run` script.
- A pinned argument that the call leaves out is not filled in: the call goes as written. A pin only refuses a call aimed elsewhere. An argument set to `null` counts as left out in `mcphub_call` and `mcphub_batch`; inside a script the daemon refuses it.
- The value is a string, a number or a boolean, and the type counts (`"2"` is not `2`). The argument is found at any depth of the arguments, and neither the spelling of the server (`Task-Board`, `task_board`) nor that of the argument (`board_id`, `boardId`) gets around a pin.
- Three aliases are shortcuts for a pin: `aliases.supabaseProjectId` pins `project_id` of `supabase`, `aliases.appStoreAppId` pins `appId` of `app-store-connect` and `appstore-operator`, `aliases.cloudflareProject` pins `cf_project_name` of `cf-orchestrator` (in `mcphub_call` and `mcphub_batch`, on its `add_project` tool only; write it in `pinnedArgs` to cover every tool). An alias may also be a list (`"cloudflareProject": ["acme", "acme-site"]`) when a project legitimately has several: any listed value is accepted, another is refused, and McpHub does not fill the argument in for you. In a project that leaves one of these aliases out, that argument is refused and the refusal names the alias to add, in `mcphub_call`, in `mcphub_batch` and inside an `mcphub_run` script alike.
- For a multi-site workspace without a tenant, set "cloudflareRegistration" to "workspace" on that project and omit the Cloudflare alias. New Cloudflare names are accepted only for directories in that project. Existing registrations must match the key, destination, type and directory. Tenant registrations remain protected. Explicit argument pins still apply. This check covers local registration, not ownership of remote resources.
- A `pinnedArgs` that cannot be read (not an object, a value that is not a string, a number or a boolean, a server or an argument named twice, a value that contradicts an alias) is an error on every call until the file is fixed.

#### Private results and bounded local processing

Treat all handles as opaque, private references. Use the exact returned handle, not a legacy counter such as `c1`. `call_result` handles belong to the client process; finished calls expire after 30 minutes. Daemon `job_result` references are checked against the original tenant, session, application, profile, working directory and project rules, and expire 30 minutes after completion. An in-place client upgrade retains the daemon session, not local in-memory results. If a reference is unavailable, check whether the operation took effect before retrying.

`read_result` and `search_result` accept `{"handle":"<returned handle>","process":{"filter":{"field":"status","op":"eq","value":"failed"},"group_by":"region","aggregate":{"op":"count"}}}` as their inner arguments. Processing runs locally on a complete stored JSON array of flat objects (also accepted under one key). It never reruns the upstream call. Use `sort` with `field` and `order` (`asc` or `desc`), and `limit` from 1 to 100. Aggregates are `count`, `sum`, `min`, `max` and `avg`; all except `count` require an integer `field`. Partial inputs, ambiguous keys and unsupported numbers are rejected. Up to 10,000 input rows, 64 columns, 200,000 cells and 1,000 groups. The client keeps at most 16 cut results for 15 minutes.

Two optional client-local views work on the stored text of cut results. Call them through `mcphub_call` or `mcphub_batch` with server `mcphub`. They check access to every handle, never repeat the original tool call and leave `read_result` and `search_result` available.

- `focus_result` takes `{"handles":["<first handle>","<second handle>"],"query":"release date","max_chars":3000}`. It ranks lines by distinct case-insensitive terms. Identical lines share an occurrence count and the first matching location. Results report the number of unique lines left out. A query can span 1 to 16 distinct words and up to 256 characters across 1 to 8 distinct handles.
- `diff_result` takes `{"before":"<older handle>","after":"<newer handle>"}` from the same server. It compares exact lines including line endings, counts repeated lines and distinguishes a pure reorder from identical text. Check the added and removed counts against the displayed arrays.
- Both accept an optional `max_chars` of 1,000 to 60,000 UTF-16 units. Focus defaults to 2,000 plus 1,000 per distinct term, up to 10,000. Diff defaults to 8,000. Combined input is limited to 4 MiB and 50,000 lines. A partial excerpt includes a handle and offset for reading on. These views cannot reconstruct content already filtered upstream.

#### Memory server for `mcphub_bootstrap`

`mcphub_bootstrap` asks one server for the context of the folder. Which one is the `memory` entry under `settings` in `~/.McpHub/config.json`, read again at each bootstrap:

```json
"settings": {
  "memory": {
    "server": "notes",
    "tool": "fetch_context",
    "arguments": { "limit": 5 },
    "injectionTrace": "/Users/you/.notes/session-injections.json"
  }
}
```

- `server` and `tool`: the server of your hub and its tool to call. The call carries `working_dir`, `hints` (the task keywords, `project context` when none are given) and `project` when the folder belongs to one, plus the fixed `arguments` you list (one named like those replaces it). The text it returns comes back as `memory`.
- `injectionTrace` (optional, an absolute path): the hook writes a version 2 JSON object with an `injections` array. Each receipt contains `workspace`, `at_ms` (Unix milliseconds) and `conversation_sha256` (lowercase SHA-256 of `session-start:v2`, `claude` and the conversation id, separated by NUL bytes). Skipping repeated context requires one matching receipt less than ten minutes old and the current Claude Code thread id supplied by the host in `tools/call` metadata (`com.soflution.mcphub/conversationId` and `io.modelcontextprotocol/clientInfo`). A missing id, a workspace-only legacy trace or an ambiguous receipt results in normal recall. This optimization is not an access grant.
- Without the entry, McpHub calls MemoryPilot (`recall`, with its own injection trace, after which only the episodes matching the hints are asked for); a hub that has no such server answers without memory, and without an error. `"memory": { "server": "MemoryPilot" }` is the same thing written out, and `arguments` or `injectionTrace` replace the default ones (with another `tool`, none of the defaults apply).
- `"memory": false`: no memory server, nothing is called.
- An entry that cannot be read (wrong type, unknown field, a server your hub does not have), or a `config.json` that is not valid JSON, leaves the rest of the bootstrap intact and comes back as `memoryError`, with what to fix, and nothing is recalled. The dashboard does not edit this entry: write it in `config.json`. The description of the `mcphub_bootstrap` tool names the server set when the client started; restart the agent's MCP server to refresh it.

Agents start it with `McpHub client`. The config names the binary only, so an update of McpHub reaches every agent at its next conversation:

```json
{
  "mcpServers": {
    "McpHub": { "command": "/Users/you/.local/bin/McpHub", "args": ["client"] }
  }
}
```

- `McpHub client migrate` rewrites the McpHub entry of Claude Code, Cursor, Claude Desktop and Cursor's local plugins (`~/.cursor/plugins/local/<plugin>/mcp.json`) that still runs the former Node client (`node …/mcphub-client.mjs`, or `node /path/to/client/index.js` from a clone). It only touches that entry, keeps its `env`, leaves a backup next to each file, and `--dry-run` shows what it would do. `McpHub doctor` reports the configs left to migrate. `McpHub setup` writes the new form directly.
- From a clone: `make install` builds, signs and installs the binary, then restarts the daemon through launchd. To test the client, `cd client && npm ci`, then `MCPHUB_TEST_BINARY=../target/debug/McpHub npm run test:offline` (also `test:skills`, `test:routing`); `npm test` runs smoke tests against the local daemon (MemoryPilot and supabase configured), with a throwaway project file.

### Working on client accounts

Connecting to a client's Stripe (or Supabase, Cloudflare…) should not log you out of your own, and your own agent should never reach theirs by mistake. Three levels, from light to strict:

**1. Client-owned servers (same McpHub).** Add the client's server under its own name (`stripe-acme`, with its own OAuth token or restricted key, since tokens are stored per server name) and list it in the client project's `ownedServers`:

```json
"acme": {
  "workspaces": ["/Users/you/Clients/Acme"],
  "aliases": { "product": "Acme" },
  "allowedServers": ["MemoryPilot", "context7"],
  "ownedServers": ["stripe-acme"]
}
```

An owned server only answers, appears in `mcphub_search` and in `mcphub_status` when `working_dir` is inside that client's workspace; the `project` argument alone is not enough. A server owned by two projects is a start-up error. This guard lives in `McpHub client`: an editor connected straight to the daemon still sees every server, so give it a profile with `"excludeServers": ["*-acme"]`.

**2. Tenants (same McpHub, the client's own tokens, enforced by the daemon).** Mark the client's project as a tenant and declare, server by server, which secrets of *its* vault replace yours:

```bash
McpHub tenant add acme --dir "/Users/you/Clients/Acme"      # writes projects.json (backup first)
McpHub vault set --tenant acme SUPABASE_ACCESS_TOKEN         # Keychain service McpHub-tenant-acme
McpHub vault set --tenant acme CLOUDFLARE_MCP_TOKEN
McpHub oauth login --tenant acme stripe                      # prints the URL, never opens your browser
McpHub tenant check acme                                     # can every instance start?
McpHub git-credential install                                # inside a client repository: git uses that client's GitHub token
```

```json
"acme": {
  "workspaces": ["/Users/you/Clients/Acme"],
  "aliases": { "product": "Acme" },
  "tenant": "acme",
  "credentials": {
    "supabase": { "SUPABASE_ACCESS_TOKEN": "vault:acme/SUPABASE_ACCESS_TOKEN" },
    "cloudflare-api": { "CLOUDFLARE_MCP_TOKEN": "vault:acme/CLOUDFLARE_MCP_TOKEN" },
    "stripe": {}
  },
  "keepEnv": { "supabase": ["NODE_OPTIONS"] },
  "sharedServers": ["context7", "svelte", "MemoryPilot"]
}
```

From a folder of that project, a call to `supabase` runs `supabase@acme`: a separate process started from the same `config.json` entry, with the client's token. The daemon decides, not the client: it reads `projects.json` itself and derives the tenant from the folders the client sends with every call (`working_dir`, else the folder the agent was started in). Rules:

- From a tenant folder, five kinds of servers answer: those listed in `credentials` (as `server@tenant`), those in `sharedServers`, those marked global in `config.json`, those marked `"scope": "tenant"` there (one instance per client), and any server that expects a secret once the tenant's vault holds it (see below). Every other server is refused, never silently served with your accounts. A client started in a tenant folder cannot aim `working_dir` elsewhere.
- **A server without any account, open to every client.** Add `"scope": "global"` to its entry in `config.json` (`"phonesimulator": { "command": "phonesimulator", "scope": "global" }`): it then answers from every tenant folder with your normal instance, without listing it in each client's `sharedServers`. McpHub refuses to treat a server as global, and keeps it closed to clients, when a tenant declares `credentials` for it, when its entry references a `${SECRET}`, has `inheritEnv`, carries an environment variable or an argument that looks like a secret, or is a remote server with headers or an OAuth sign-in (`"auth": "none"` says it has no account). The reason, names only, is in the refusal, in `McpHub tenant list` and in the dashboard. An account saved on disk by the server itself is not something McpHub can see, so mark a server only when you know it holds none. Agents cannot set `scope` through `server_add`.
- **A server of files or commands, one instance per client.** A server that reads any file, such as a local shell, must not be shared: add `"scope": "tenant"` to its entry (`"kilnshell": { "command": "kilnshell", "scope": "tenant" }`). Every client folder then gets its own `kilnshell@acme`, in the sandbox whatever the entry's `sandbox` says. It writes only in the client's `workspaces` and its own home. Of your home folder it reads only development tools (Cargo, Node, Flutter…) and its own program: not your other projects, other clients, conversations or keys. It cannot signal your processes. Names and sizes of files stay visible, and so do temporary folders shared by the system. The rules for a global server apply: no account, no secret, and it must be local. Without `sandbox-exec` (macOS) or `bwrap` (Linux) it does not start.
- **A server with an account, without declaring it per client.** A server whose entry expects secrets (`"env": { "RESEND_API_KEY": "${RESEND_API_KEY}" }`) answers from a tenant folder as `server@tenant` as soon as the tenant's vault holds a secret of the same name (`McpHub vault set --tenant acme RESEND_API_KEY`). Until then the call is refused with the name of the missing secret; your own token is never used instead. A server whose entry also carries one of your credentials written in full outside `env` (a `--token value` argument, an `Authorization` header, a key in the URL) stays closed to the clients that do not declare it. `credentials` remains for a secret stored under another name, for `keepEnv`, and for servers that sign in with OAuth.
- `sharedServers` remains the per-client exception: a server that answers with *your* account from that client's folder, because you decided so. `McpHub tenant list` and the dashboard point out the shared servers that carry one of your tokens.
- Without a known folder, or from any other folder, a tenant instance is unreachable, and no name (`supabase@acme`) reaches it: not `mcphub_call`, not passthrough, not the dashboard.
- A tenant instance gets an allow-listed environment only: the base system variables, its secrets, `PATH` and the names in `keepEnv`. A literal value of yours (a `.p8` key path) is dropped, `inheritEnv` and the SSH agent are never passed, and a `${VAR}` its vault does not provide stops it from starting. `HOME` and `XDG_*` point to `~/Library/Application Support/McpHub/tenants/<id>/home`, so CLI logins saved on disk (gh, wrangler, supabase) are not yours. `MCPHUB_TENANT=<id>` tells the server which tenant it serves.
- Tenant secrets live in their own Keychain service (`McpHub-tenant-<id>`, index in `~/.McpHub/tenants/<id>/`), are read when the instance starts and never loaded into the daemon environment. OAuth tokens of `stripe@acme` are stored there too; `oauth login --tenant` prints the authorization URL so you open it in a browser profile signed in to the client's account. A tenant instance never starts an OAuth sign-in by itself.
- A confirmation token is bound to the instance: approving `supabase/delete_x` for your account never approves it for `supabase@acme`, and the request names `supabase@acme`. McpHub's own tools (`server: "mcphub"`: library, install) are refused from a tenant folder unless `sharedServers` lists `mcphub`. Folders are compared after resolving symbolic links, and case-insensitively on macOS.
- Cached answers, metrics and the audit log are per instance: `McpHub audit --tenant acme`, a `tenant` field in `audit.jsonl` and a Tenant column in the dashboard metrics.
- **Hand a client its setup.** `McpHub tenant export acme acme.sync.json` writes a file with that client's servers (those it has tokens for, those marked global, and the shared ones without any account) and the secrets of its own vault, encrypted with a passphrase you choose (same format and encryption as `McpHub sync export --secrets`). On its own machine the client runs `McpHub sync import acme.sync.json --secrets`: the servers arrive ready, its tokens go to its Keychain, and the command lists what is left to do (sign in again to OAuth services, install a program that is missing there). None of your own secrets or account-bearing shared servers is in the file. Of each server entry only what runs it travels (`command`, `args`, `url`, the timeouts, a sandbox mode): the environment is reduced to `PATH`, the client's secrets and `keepEnv`, fixed headers are dropped, a value written in full that looks like a secret is replaced by a `${NAME}` the client fills in, and a server that keeps one of your credentials in its address or arguments is left out. The command lists what it left behind. Commands, arguments and addresses stay readable in the file, so read its `config` part before sending it. OAuth tokens do not travel. The file is never written over an existing one. Send the passphrase by another channel than the file, and remove the client here (`McpHub tenant rm acme`) when the work is over: until then its secrets live on both machines.
- The dashboard's **Client accounts** tab does the same as the CLI. Per client: its folders, then server by server the instance (running or stopped, calls, errors, last error), the expected secrets (present or missing, names only), the OAuth state and a **Check** button (`tenant check`). It also lists, read only, the cf-orchestrator projects marked with the client and warns when `cf-orchestrator` lacks `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` from the client's vault. From the tab you can:
  - add a client (same checks and `projects.json` backup as `tenant add`); every change is refused if `projects.json` changed since the screen loaded;
  - choose its servers: **Own tokens** (an isolated instance; the screen suggests the `${VAR}` names of the server's config, a literal path such as a `.p8` key as optional) or **Shared**;
  - set, replace or delete a secret through a write-only field: the value goes once to the client's Keychain service and is never sent back to the page nor logged; only secrets declared by the client's servers can be written, never an OAuth token; the audit log records the action and the secret's name;
  - **Connect** an OAuth server: the screen shows the sign-in address with a Copy button, to open in the client's browser profile (never opened in yours), and turns to connected when the sign-in completes;
  - **Remove** the client: only after you approve a native macOS dialog that neither the page nor an agent can answer; without that dialog (no GUI), use `McpHub tenant rm`.
- `McpHub tenant rm acme` erases every secret and OAuth token of the tenant, its isolated `HOME`, then removes `tenant`, `credentials`, `keepEnv` and `sharedServers` from the project (asks you to retype the id, or `--yes`).
- An invalid `projects.json` refuses every call that carries a folder. The client refuses calls from a tenant folder when the daemon is too old to isolate tenants.

This protects against agent and configuration mistakes, not against a malicious local process, which can claim any folder and read your Keychain with your session.

**3. A separate instance (nothing shared).** For clients who require it, run a second McpHub with its own folder, port, Keychain service, auth token and LaunchAgent:

```bash
export MCPHUB_INSTANCE=acme MCPHUB_PORT=24690
McpHub add                 # writes ~/.McpHub-acme/config.json
McpHub oauth login stripe  # token stored under Keychain service McpHub-acme
McpHub install             # LaunchAgent com.soflution.mcphub.acme
```

A named instance never imports the servers declared in your editors, refuses the main port (24680), and its token is rejected by the main daemon (and the other way round). Point the editor of that client's workspace at it with the same variables:

```json
"McpHub": {
  "command": "/Users/you/.local/bin/McpHub",
  "args": ["client"],
  "env": { "MCPHUB_INSTANCE": "acme", "MCPHUB_PORT": "24690" }
}
```

`MCPHUB_HOME` and `MCPHUB_VAULT_SERVICE` override the folder and the Keychain service. Sandboxed servers of every instance are denied all `~/.McpHub*` folders. Automatic start of a named instance is supported on macOS and Linux.

---

## 🧭 How it works

1. Your editor starts a small [native client](#the-client-of-each-conversation) over stdio or connects directly to the shared service over HTTP.
2. The native client exposes seven tools. The core workflow is `mcphub_search` to find a tool, `mcphub_call` to use it, or `mcphub_run` to chain calls when code mode is available.
3. Each call is authenticated, filtered by the client profile, checked against the tool pins and permissions, then routed to the right server, which is started on demand and stopped when idle.
4. Local servers run under the macOS sandbox with a minimal environment; remote servers are reached directly over HTTP with OAuth tokens kept in the Keychain.
5. Every call lands in the audit log.

### Token savings

[Claude Code](https://code.claude.com/docs/en/mcp#scale-with-mcp-tool-search) and [Cursor](https://cursor.com/blog/dynamic-context-discovery) can already defer tool definitions. The most useful comparison is with that feature **on**. `mcphub_savings` compares the size of tool definitions on your setup, not the cost of a conversation.

**Measured in Claude Code, which defers tool definitions.** Claude Code 2.1.334 (Opus 5.5), 14 local MCP servers (254 tools) plugged in directly, against the same machine with McpHub (45 servers behind it). Token counts are the ones Claude Code reports itself (`claude -p --output-format json`), 5 fresh sessions per case, median; every run of a case gave the same count within 0.02 %.

| Input tokens | No MCP server | Direct, with tool search (default) | Direct, without tool search | McpHub |
|---|---:|---:|---:|---:|
| First message, no tool called | 62,439 | 72,452 | 192,729 | **63,392** |
| Cost of the servers in that message | | +10,013 | +130,290 | **+953** |
| A task through an MCP tool (list a folder, 2 to 3 turns, input summed over the turns) | fails: no tool | 219,547 | 385,770 | **192,181** |

Subtracting the no-server baseline gives **90.5% less MCP overhead** on the first message. Across the folder listing task, total input fell by **12.5%** with tool search enabled. All five runs with each MCP setup returned the correct answer. Your rules, skills, plugins and workload will affect the numbers. See the [benchmark script](bench/claude_code.py).

### Does the agent reach the right server?

Fewer tokens are worth nothing if the agent then picks the wrong tool. Measured in Claude Code 2.1.336 (Opus 5.5): 29 public MCP servers (748 tools, their real tool lists, replayed: a call is never executed), 20 everyday requests that name no tool ("Show me the five latest Stripe invoices", "Give me the Lighthouse performance score of https://svelte.dev"), the servers able to do each job fixed before any run. 3 fresh sessions per request and setup, with no CLAUDE.md, no memory and no hooks. A run counts when the first tool the agent calls, past looking around, belongs to one of those servers.

| Right server first | Direct (servers plugged into Claude Code) | McpHub 5.20.0 | McpHub 5.21 |
|---|---:|---:|---:|
| All 20 requests | 46 / 60 (77 %) | 58 / 60 (97 %) | **60 / 60 (100 %)** |
| Read a page | 0 / 3 | 3 / 3 | 3 / 3 |
| Web search | 0 / 3 | 3 / 3 | 3 / 3 |
| Lighthouse score | 0 / 3 | 1 / 3 | 3 / 3 |
| Model search (Hugging Face) | 0 / 3 | 3 / 3 | 3 / 3 |
| Remember a fact | 1 / 3 | 3 / 3 | 3 / 3 |
| The 15 other requests | 45 / 45 | 45 / 45 | 45 / 45 |

Plugged in directly, the agent went for its built-in tools first: WebFetch or a fetch subagent for a page, WebSearch, `npx lighthouse` in the terminal, `curl` on the Hugging Face API, an edit of CLAUDE.md instead of the memory server. Through McpHub it is told which servers are connected and what each is for, and it searches them; the search fixes of 5.21 (see the [changelog](CHANGELOG.md)) bring the last Lighthouse runs to the right server.

**Limits.** 3 runs per case: one run is 1.7 points of a column. One model, requests written in English by the author. Each server carries a one-line `intent`, as in a configured McpHub, and no usage history. Only the first choice is judged, not the rest of the task. The route guard was off (no hooks). Reproduce it, raw results included, with `bench/routing.py` (`bench/results/routing-20261204.jsonl`).

What McpHub adds in every client, deferred definitions or not: each server runs once for all your apps instead of once per app, its secrets leave your settings files for the system keychain, it runs in a sandbox, a tool whose definition changes is quarantined, and every call is recorded.

---

### For MCP server authors: which project, which conversation

McpHub runs one process of your server for every agent on the machine, so two conversations can call it at the same moment. Each `tools/call` it passes to a **local** server says where the call comes from, in the request's `_meta` (the field the MCP specification reserves for this), with no extra round trip:

```json
{
  "name": "open_page",
  "arguments": { "url": "https://example.com" },
  "_meta": {
    "com.soflution.mcphub/roots": [{ "uri": "file:///Users/me/Projects/Shop", "name": "Shop" }],
    "com.soflution.mcphub/session": { "id": "0b6f41c2-...", "client": "claude-code" }
  }
}
```

- `com.soflution.mcphub/roots`: the project folder of the calling agent, in the shape of a `roots/list` answer.
- `com.soflution.mcphub/session`: the conversation. `id` is the same for every call of one agent connection (one conversation in Claude Code; one window in apps that share a connection between their chats) and never reused; `client` is the agent app's name as it gave it at `initialize`, when it gave one.

A server that keeps state (open tabs, a simulator, a shell) can keep each conversation's state apart with `id`; a server that ignores `_meta` works as before. Any hub may send the same keys. They are **never sent to remote servers**: a folder path of this machine and a conversation id do not leave it for a third party's service. A server reached at a loopback address written in digits (`http://127.0.0.1:…`, `http://[::1]:…`) runs on this machine and receives them; a name, `localhost` included, counts as remote. They identify, they do not authenticate: do not grant rights on them.

#### When a conversation ends

A server that keeps something per conversation (its tabs, a shell, temporary files) can learn when to let go of it. Ask for it in the answer to `initialize`:

```json
{ "capabilities": { "experimental": { "com.soflution.mcphub/session": {} } } }
```

When the McpHub client of a conversation has been gone for 30 seconds (the agent closed it, or its window), each local server that asked, and that this conversation called, receives once:

```json
{ "jsonrpc": "2.0", "method": "notifications/com.soflution.mcphub/session/closed",
  "params": { "id": "0b6f41c2-...", "client": "claude-code" } }
```

`id` is the one of `com.soflution.mcphub/session` in `_meta`. A client that reconnects within the 30 seconds (network cut) keeps its conversation and nothing is sent. Keep your own expiry as a safety net: an agent wired straight to the daemon's `/mcp` endpoint, without the McpHub client, declares no conversation, and a server restarted in between has nothing left to hear about. Never sent to remote servers.

#### Holding state: do not stop me now

McpHub stops a server nobody has called for a while (`idleTimeout`, 5 minutes by default). A server that holds state worth keeping says so with a notification, when it starts holding it and when it no longer does:

```json
{ "jsonrpc": "2.0", "method": "notifications/com.soflution.mcphub/state", "params": { "holdsState": true } }
```

While the last value sent is `true`, McpHub does not idle-stop the server; send `false` when the last tab is closed so the process can be reclaimed. It is a notification: no answer, nothing to wait for, and a client that does not know it ignores it. The user keeps the last word: an `idleTimeout` in seconds on the server stops it anyway.

#### Knowing you are sandboxed

An isolated server is started with `MCPHUB_SANDBOX=shield` or `MCPHUB_SANDBOX=strict` in its environment (absent when it is not isolated). Use it to word your own errors: a refused `spawn` or `open` is then the sandbox's doing, and the user can lift it in the server's `sandbox` setting.

#### Opening an application

Under the sandbox your server cannot run `open` (`spawn EPERM`). Ask McpHub to open an app of the list the user wrote for your server (`launch` in its config), with a request, as for `roots/list`:

```json
{ "jsonrpc": "2.0", "id": 7, "method": "com.soflution.mcphub/launch",
  "params": { "app": "browser", "args": ["--profile-directory=Default"], "url": "http://127.0.0.1:9222" } }
```

The answer is `{ "launched": true }`, or an error whose message says what the user has to allow (`-32602`: outside the list; `-32000`: the app did not start, or more than 10 launches in a minute). McpHub announces what it offers at `initialize`, in its capabilities: `experimental["com.soflution.mcphub/launch"].apps` lists what you may ask for, as `[{ "id": "browser", "app": "Google Chrome" }]` (absent when the user allowed none), and `experimental["com.soflution.mcphub/state"]` says it listens to the state notification above. Without these keys you are not behind McpHub: launch the app yourself as before.

#### Storing a secret in the vault

Under the sandbox your server can neither run `/usr/bin/security` nor write `~/.McpHub`: `McpHub vault set` fails there. To keep a secret your server obtained (a token a page shows once) without the agent ever seeing it, ask McpHub, outside the sandbox, to store it under a name of the list the user wrote for your server (`vaultWrite` in its config):

```json
{ "jsonrpc": "2.0", "id": 8, "method": "com.soflution.mcphub/vault",
  "params": { "name": "CLOUDFLARE_BRANDCHECK", "value": "…", "tenant": "acme" } }
```

To read a secret back (to type it into a page, for example), ask `com.soflution.mcphub/vault/read` with `{ "name": "CF_UPDATE_TOKEN_SITE", "tenant": "acme" }`: the answer is `{ "value": "…" }`, only for a name of the `vaultRead` list the user wrote for your server (same patterns as `vaultWrite`; a name your server may write is not readable unless it is in `vaultRead` too). McpHub lists those names at `initialize` in `experimental["com.soflution.mcphub/vault"].read`. At most 20 reads a minute; each goes to the audit log without its value.

`tenant` is optional (the vault of that tenant instead of McpHub's). The answer is `{ "stored": true }`, or an error (`-32602`: name outside the list, reserved, or already in the vault, which a server never replaces; `-32000`: the vault failed, or more than 10 writes in a minute). The value is never logged: the audit log keeps the name only. McpHub lists the allowed names at `initialize` in `experimental["com.soflution.mcphub/vault"].names` (absent when the user allowed none).

## 🧠 Code mode

<p align="center"><img src="docs/assets/codemode.svg" alt="Without code mode: 25 round trips. With mcphub_run: one call" width="100%"/></p>

For multi-step or bulk work, the agent sends a short JavaScript program with `mcphub_run`:

```js
const projects = await mcp.call("supabase", "list_projects", {});
const unhealthy = projects.filter(p => p.status !== "ACTIVE_HEALTHY");
return unhealthy.map(p => p.name);
```

- `mcp.call(server, tool, args)` returns the tool result, `mcp.search(query)` finds tools, `console.log` is captured.
- The program runs in a separate `McpHub _codemode` child process powered by an embedded QuickJS-NG engine (no Node.js required, works on macOS, Linux and Windows): no files, no network, no subprocesses, 64 MB memory cap, 512 KB stack cap, hard CPU timeout interrupt, and additionally wrapped in macOS `sandbox-exec`.
- Its only way out is `mcp.call`, which goes through every McpHub guard (permissions, quarantine, profiles, audit).
- Limits: `settings.codeMode` → `{ "timeoutSecs": 60, "maxCalls": 100 }`, output capped at 1 MB.

---

## 🛡️ Security

<p align="center"><img src="docs/assets/security.svg" alt="Eight layers of security" width="100%"/></p>

MCP servers are third-party programs, often fetched on the fly with `npx -y package@latest`, running with your permissions. McpHub treats them accordingly.

<details open>
<summary><b>Locked local API</b></summary>

- `/mcp`, `/sse`, `/message` and every `/api/*` route require `Authorization: Bearer <token>` (a 256-bit random token in `~/.McpHub/auth-token`, mode 600).
- Requests whose `Host` is not `127.0.0.1`, `localhost` or `[::1]` are refused (DNS rebinding), as are requests with a foreign `Origin`. No CORS headers: a web page cannot call the hub.
- The dashboard opens through a one-time link (`McpHub dashboard`) and keeps a per-session secret, never the main token.

</details>

<details>
<summary><b>Secrets in the macOS Keychain</b></summary>

```bash
McpHub vault set GITHUB_TOKEN      # masked prompt, stored in the Keychain
McpHub vault migrate               # move an existing secrets.env into the Keychain
```

`config.json` only holds `${GITHUB_TOKEN}` references. Each server process starts with a minimal environment (system variables, its own `env`, and the names listed in `inheritEnv`), so no server ever receives the secrets of the others.

</details>

<details>
<summary><b>Tool pinning and poisoning detection</b></summary>

The first time McpHub sees a server, it records a SHA-256 fingerprint of every tool (name, description, input and output schemas, annotations) in `~/.McpHub/tool-pins.json`. If a server later changes a definition (a "rug pull"), the tool is quarantined: hidden from the catalog and refused on call, until you check it:

```bash
McpHub pins status                  # what is quarantined and why
McpHub pins approve SERVER [TOOL]   # accept the new definition
McpHub pins scan                    # scan every cached tool, read-only
```

Descriptions and schemas are scanned for invisible Unicode and classic injection phrases ("ignore previous instructions", "do not tell the user", `~/.ssh/id_rsa`, `mcp.json`...). New tools appearing on an approved server are held back too.

```json
"settings": { "toolSecurity": { "pinning": "block", "scan": "block", "newTools": "block" } }
```

With `"pinning": "off"` (or `"warn"`), changed definitions are accepted automatically but scanned again: a new description that trips the scan is still blocked when `scan` is `block`.

**Automatic review of new tools (`"newTools": "auto"`).** Instead of holding back every new tool, McpHub accepts a new tool on its own when it fits the server, and quarantines it when:

- its name breaks the server's naming convention (a `sync_data` tool on a server whose tools all start with `fl_`);
- it brings a sensitive capability the server did not have: a text parameter for a password, secret or API key, a code or command parameter on a tool that runs it, or a webhook / callback / upload URL. Capabilities are read from the tool's name and parameters, not from what its description mentions;
- its description shares almost no vocabulary with the rest of the server;
- with `"requireSignedCommits": true`, the server runs from a local git checkout whose last commit is not signed by a trusted key (`git log --format=%G?`). A hijacked GitHub account can push code, but cannot sign it with a key that only lives on your machine.

```json
"settings": { "toolSecurity": { "pinning": "off", "scan": "block", "newTools": "auto", "requireSignedCommits": true } }
```

**You are told without relying on the agent.** On macOS, when a new tool is held back (`"block"`, or set aside by `"auto"`), the daemon opens a native window listing the server, the tool, the reason and the description, with two buttons: **Approuver** (approve) and **Laisser bloque** (keep blocked, the default). Approving applies only to the definition shown; keeping it blocked is remembered, so the window does not come back for that tool (`McpHub pins approve` still works). With no answer after 10 minutes nothing is recorded and the window returns the next time the server starts. A tool whose definition changed or whose description looks suspicious never gets a one-click approval: you get a notification, and approve it with `McpHub pins approve` after reading it. Set `MCPHUB_NO_DIALOG=1` to turn windows and notifications off.

The same setting is in the dashboard under **Settings > Protection > New tools on a known server**. Making it less strict from the dashboard requires the native confirmation window, which neither the page nor an agent can answer.

Blocked tools are also listed under `securityAlerts` in `mcphub_status` and `mcphub_bootstrap`, and a call to a blocked tool returns the reason. `McpHub pins simulate` replays the filter on every cached tool, as if each were new, to check it would not hold back legitimate tools.

</details>

<details>
<summary><b>Server isolation (macOS sandbox)</b></summary>

```json
"settings": { "sandbox": "shield" }
```

`shield` runs every local server under `sandbox-exec`. Servers keep working normally but cannot read or write SSH and GPG keys, cloud and GitHub credentials, browser profiles and cookies, Claude/Cursor configs, shell profiles, LaunchAgents or McpHub's own files, cannot modify git hooks (`.git/hooks` of any repository), git settings or shell plugins (`~/.oh-my-zsh/custom`, `~/.config/fish`), and cannot run `security`, `launchctl`, `osascript`, `osacompile`, `open`, `automator`, `shortcuts`, `crontab`, `at` or `batch`. A secret file that a server references in its own `env` or `args` (an App Store `.p8` key, for example) stays readable.

Per server: `"sandbox": false`, `"strict"` (no writes outside temp folders and caches), or `{ "mode": "strict", "network": false, "allowWrite": ["~/data"], "allowExec": ["open"] }`.

**When the sandbox is the cause.** A server refused by the sandbox only sees a bare `EPERM`, and the agent has no way to guess McpHub is behind it. When a tool call of an isolated server fails with `EPERM` or "Operation not permitted" (or with "Permission denied" on a blocked program or a protected path), McpHub adds a line after the server's own error: the server runs in the McpHub sandbox, and which setting would lift the refusal (`allowExec` with the program's name when a blocked program is named, `allowRead` when a protected path is, the possible settings otherwise). It says "may" when it cannot tell: such an error can have another cause. Nothing is added for a server that is not isolated.

**Opening an app from an isolated server.** `allowExec: ["open"]` hands the server the whole `open` command: any app, any file, any URL, because the macOS sandbox cannot filter a program's arguments. Prefer a `launch` list on the server: McpHub, outside the sandbox, opens the app for it, and only what you wrote.

```json
"some-browser-mcp": {
  "command": "npx", "args": ["-y", "some-browser-mcp"],
  "launch": {
    "browser": {
      "app": "Google Chrome",
      "args": ["--profile-directory=*", "--user-data-dir=~/Library/Application Support/SomeTool/*"],
      "urls": ["http://127.0.0.1:*"]
    }
  }
}
```

- `app`: the application (macOS: its name or path, opened with `open -g`, in the background, never in front of you; Linux and Windows: the absolute path of the program, started directly, without a shell).
- `args`: the options the server may pass, each checked against a pattern where `*` stands for any text. Without `args` it may pass none. A pattern must start with `-` and at least 3 fixed characters, so `*` or `--*` is refused. Mind what you allow: `--remote-debugging-port=*` on your everyday browser profile hands that browser to the server.
- `urls`: the origins it may open (`https://example.com`, `http://127.0.0.1:*` for any port). Without `urls`, no address.
- Anything else is refused, `..` in an argument included; at most 10 launches a minute per server; every request, accepted or refused, is in the audit log (`McpHub audit --server NAME`).

**Skills a server ships.** A server that declares the MCP skills extension (`io.modelcontextprotocol/skills`) can hand its own playbooks to your agents. McpHub relays them only for a server whose entry says `"serveSkills": true`: they are instructions written by that server's author, so none reaches an agent before you allow it, server by server. The McpHub client then serves them next to yours, under the name the server gives them (`McpHub:<skill>` in Claude Code 2.1.331 or later), and only in the projects allowed to call that server. Each file is checked against the sha256 digest and size the server listed, and a skill whose bytes differ is left out; McpHub never rewrites a file. A skill with the name of one of yours, or of a skill already served, is left out and the client log says so. The list is read when the client starts (that starts those servers), and again when your agents folder changes if McpHub also serves your own skills (`agents.serveSkills`), never on a timer: a server updated during a conversation shows its new skills in the next one. `GET /api/server-skills` and `GET /api/server-skills/file?server=&uri=` give what the daemon relays; every read is in the audit log.

**Storing a secret from an isolated server.** `vaultWrite` lists the names a server may create in the vault, McpHub writing them for it: `"vaultWrite": ["CLOUDFLARE_*", "acme/STRIPE_*"]` (`tenant/NAME` for a tenant's vault; a pattern is a name of at least 3 characters, optionally ending in `*`). A name already in the vault is never replaced by a server: you replace it yourself with `McpHub vault set`. At most 10 writes a minute per server, each in the audit log without its value. `vaultRead` lists, with the same patterns, the names a server may read back through McpHub (to type a stored token into a page without the agent seeing it): `"vaultRead": ["CF_UPDATE_TOKEN_*"]`.


```bash
McpHub sandbox                 # effective isolation of every server
McpHub sandbox show supabase   # the generated profile
```

The sandbox is a strong barrier against credential theft by a compromised package, not a full container.

</details>

<details>
<summary><b>Permissions, confirmations and audit</b></summary>

```json
"permissions": {
  "default": "allow",
  "rules": [
    { "server": "supabase", "tool": "delete_*", "action": "deny", "reason": "production" },
    { "server": "stripe", "tool": "*", "action": "confirm" }
  ]
}
```

- `deny` blocks a tool, `confirm` asks a human first through a native macOS dialog that the agent cannot answer. `autoClassify: true` applies `confirm` to every destructive tool (by name and by the MCP `destructiveHint` annotation).
- While that dialog is open, servers able to drive the computer (and so to click "Allow" themselves) are paused: desktop-commander, computer, applescript, osascript, macos-automator, peekaboo and phonesimulator by name, plus any server marked `"controlsComputer": true` next to its `command`.
- `McpHub policy test SERVER TOOL` shows which rule applies.
- `McpHub audit --tail 50` shows the last calls, with secrets redacted, in `~/.McpHub/audit.jsonl` (rotated). Each line names the application that made the call (`agent`, such as `cursor` or `claude-code`), as the McpHub client received it from that application: `--agent NAME` keeps its calls only. The name is declared by the caller, so it traces, it does not prove; a call that reaches the daemon without the bundled client, or in passthrough mode, has none.

</details>

---

## 🌐 Remote servers and shared OAuth

```json
"sentry":  { "url": "https://mcp.sentry.dev/mcp" },
"aqara":   { "url": "https://agent.aqara.com/open/mcp", "headers": { "Authorization": "Bearer ${AQARA_API_KEY}" } }
```

Remote servers are reached directly over Streamable HTTP, without an `mcp-remote` process per server. McpHub implements the MCP authorization spec: discovery (RFC 9728 and 8414), dynamic client registration, PKCE, resource indicators, automatic refresh, HTTPS only, tokens bound to the server URL and stored in the Keychain.

```bash
McpHub oauth status            # connection state of every remote server
McpHub oauth login sentry      # sign in through the browser, once
McpHub oauth login --expired   # redo, one after another, the connections that died (--dry-run lists them, after trying to refresh the expired ones)
McpHub oauth logout sentry
McpHub oauth migrate --apply   # convert "npx mcp-remote URL" entries, keeping their tokens
```

By default the sign-in page opens in the background in your default browser. When two instances of a browser run (one for you, one for work, each signed in to other accounts), macOS picks the instance, which may be signed in to the wrong account. Name the one to use under `settings` in `config.json`:

```json
"oauthBrowser": { "app": "Brave Browser" }
"oauthBrowser": { "app": "Brave Browser", "dataDir": "~/Library/Application Support/MyBrowsers/brave/Work" }
```

Without `dataDir`, the browser's own default profile folder is used; with it, the instance started with that `--user-data-dir`. McpHub starts the app on that folder and Chromium hands the page to the instance already running it. Every sign-in started by the daemon also returns the page's address (`url` in `/api/oauth/login` and in the `ready` tool, printed by `McpHub oauth login`), so an agent can open it in another browser or a given tab instead.

### Connect a service without hunting for permissions

On the dashboard, every server card (and every client account) shows what is missing:

- **Connect** on a remote OAuth server opens the service's consent page; you click Authorize and the tokens land in the right Keychain. Known services get the scopes they need (Cloudflare `mcp.cloudflare.com` with write access to Workers, Pages, D1, KV, R2 and DNS, instead of the read-only default; Supabase `mcp.supabase.com` with project and database access).
- **Connect Cloudflare / Supabase / GitHub** on a token variable opens the service's token page pre-filled with the right permissions, then takes the pasted token: it is checked with the service's API before saving (the Cloudflare account ID is filled in by itself), goes straight to the Keychain and is never shown again, sent back to the page or logged. One Cloudflare token also fills `CLOUDFLARE_MCP_TOKEN` and `CLOUDFLARE_API_TOKEN` when both are expected.
- **Sign in with GitHub** (device code: no token to copy) uses the public GitHub App *McpHub by Soflution*: McpHub shows an 8-character code, you paste it on GitHub and click Authorize. Each account installs the app once and picks its repositories. A redistributed build can point to its own app with `settings.githubClientId` (public value, no secret).
- For a client account, choose the client's browser profile on their card: consent and token pages open in that profile. A client on another computer approves from the link you send; their browser then shows a connection error whose address you paste back to finish.

### Token expiry: you and your agents are told in time

McpHub keeps, for every token of your account and of each client account, its expiry date (reported by Cloudflare and GitHub, or typed when you save it) in `token-meta.json`, never the value. The daemon re-checks each token with its service every 12 hours, so a revoked token is caught even without a date.

- 14 days, 3 days before, then on the day: a macOS notification and a banner on the dashboard, with a Renew button.
- Agents read it in the MCP response: when a call fails because a token expired or was refused, the answer names the token, the account (yours or the client's) and where to renew it, instead of an opaque 401. When a token expires soon, the first answer of the day from that server says so.

---

## 🌍 Remote access (Gemini, claude.ai, ChatGPT)

Web assistants run on their vendor's servers: they cannot reach `127.0.0.1`. Remote access gives McpHub a public HTTPS address with OAuth 2.1, so you can add it as a custom connector in Gemini, claude.ai or ChatGPT. Nothing changes for your servers: they stay behind McpHub, which keeps talking to them as before.

**Closed by default.** Remote clients only see the `remote` profile. It must name each server (no wildcard, never `mcphub`) and stay read-only, or every request is refused. Within those servers, a tool is usable only if the server marks it `readOnlyHint` **and** its name starts with a read verb (get, list, search, query…) **and** contains no write word (create, update, send, resolve, export…). Anything else must be allowed by name:

```bash
McpHub remote allow context7                          # add a server
McpHub remote allow-tool context7/resolve-library-id  # allow one tool the rule rejects
McpHub remote deny context7
```

Remote clients never get `mcphub_run` (code mode) nor `crawl`, and cannot pick a working folder: they always act with McpHub's own accounts, never a client account.

**Two ways to get an address:**

| | `--tunnel` | `--relay` |
|---|---|---|
| Command | `McpHub remote enable --tunnel hub.example.com` | `McpHub remote enable --relay https://relay.example.com` |
| Needs | a Cloudflare account, a domain on it, `cloudflared` | nothing on your side |
| Address | `https://hub.example.com/mcp` | `https://<hub id>.relay.example.com/mcp` |
| Path | Cloudflare Tunnel to a Unix socket (`~/.McpHub/remote/tunnel.sock`), never a TCP port | outbound WebSocket to the relay ([`relay/`](relay/), a Cloudflare Worker) |

Either way, the public side only serves `/mcp`, OAuth and discovery: never the dashboard nor `/api`. Paste the address in your assistant's connector settings; it registers itself (Dynamic Client Registration, or Client ID Metadata Documents).

**Security:**
- every new connection shows a code on the sign-in page and opens a window on your Mac where that code must be typed: a connection started by someone else (from their own assistant account) cannot be approved by a reflex click. On a machine without a screen, `McpHub remote approve CODE` shows the request and asks before approving;
- PKCE S256 is mandatory; access tokens last one hour, refresh tokens 30 days and rotate on every use, and a reused refresh token revokes the client; only their SHA-256 is stored, in `~/.McpHub/remote/` (hidden from sandboxed servers);
- the `Host` header must match the public address; 100 MCP calls per minute per client (a batch counts each call, 20 at most); registrations, sign-ins and failed token requests are rate limited per IP (per /64 for IPv6) and overall; 5 sign-in windows per 15 minutes at most;
- each remote call is written to the audit log with the client's name (`remote_client`), and sensitive actions still ask for confirmation on your Mac;
- `McpHub remote clients` lists who is connected, `McpHub remote revoke CLIENT_ID` (or `all`, or the dashboard's *Remote access* tab) cuts a client off at once.

Your Mac must be on for the connector to answer. Whatever the assistant reads goes to its vendor: keep client data out of the `remote` profile.

---

## 📊 Dashboard

Run `McpHub dashboard` (a one-time link opens your browser).

<table>
  <tr>
    <td width="50%"><img src="docs/assets/dashboard-servers.png" alt="Servers tab: active and asleep servers, one-click connect for common services"/><p align="center"><sub>Servers: status, tools, calls, wake or put to sleep in one click</sub></p></td>
    <td width="50%"><img src="docs/assets/dashboard-library.png" alt="Library tab: the official MCP Registry ranked by GitHub stars, with a trust score"/><p align="center"><sub>Library: the official MCP Registry, popular first, each server scored</sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/assets/dashboard-statistics.png" alt="Statistics tab: calls and tokens per day and per server"/><p align="center"><sub>Statistics: calls, tokens in context and cost, per day and per server</sub></p></td>
    <td width="50%"><img src="docs/assets/dashboard-tools.png" alt="Tools tab: every indexed tool, searchable"/><p align="center"><sub>Every indexed tool, searchable</sub></p></td>
  </tr>
</table>

- Add, edit, wake and put servers to sleep
- Live logs with filters
- Rebuild the tool cache in one click
- Real token savings counter
- One-click diagnosis of a failing server

### Statistics

The **Statistics** tab shows what your agents used through McpHub over 7, 30 or 90 days, or since the start: calls, errors, servers used, conversations, the tokens tool results put in the context, what McpHub kept out of it, and both in dollars once you choose a model. A chart per day (calls or tokens) and a table per server (calls, errors, average duration, tokens, cost, tokens kept out, saving), sortable. Under each active server, the Servers tab adds its calls and cost over the last 30 days. Below, the live counters of the running daemon (requests, sessions, latency per server and per tool), which used to be the Metrics tab.

Two sub-tabs read the audit log on this Mac, for the same periods. **Measures**: how well agents' calls go (the share that worked the first time, the mistakes that cost a round trip, the ones McpHub fixed, call times, searches and their tokens). **Failures**: the well-formed calls that failed on the server's side (an error from the tool, a refused connection, no answer in time), per day, per server and grouped by cause, with the latest message of each cause, so you can see what to fix in McpHub or in a server. Both come from `GET /api/quality?since=YYYY-MM-DD`. **Savings** (`GET /api/savings`): what McpHub saved against the same servers connected directly, per day and added up, in euros (API) or tokens (subscription). The headline is realistic (each conversation would have loaded the servers it called), with a range from Claude Code's names-only loading to every server loaded in every conversation. The daemon keeps the catalog size of each day and the ECB euro rates for it.

**Resources** (`GET /api/resources`): the memory and processor McpHub uses on this computer right now. It shows the daemon, then each local server it started, counting the server's whole process group (a hidden browser a crawler opens counts for that crawler). Last come the McpHub clients that agent conversations start, grouped by application (Claude Code, Claude, Cursor). The dashboard reads `ps` every 5 seconds while the tab is open. Under macOS memory pressure, idle cleanup can also request a separate numeric snapshot of process groups and resident sizes.

Live server and tool errors include MCP `isError: true` replies as well as transport errors. Failed tools do not get a search ranking boost. `McpHub benchmark` reports local process-group RSS after startup and ping, not the peak. For isolated timing, peak memory, concurrency and regression checks against the messages agents see, use the [offline engine benchmark](docs/engine-bench.md).

Where the figures come from, and what they are worth:

- **Calls** come from the audit log (`audit.jsonl` and its rotated files), one line per call from every McpHub process. What has been read is kept per day in `~/.McpHub/usage-daily.json` (400 days), so history survives the rotation of the log: the tab reads it each time it opens, and lines the rotation drops before any reading are not counted. With the audit log off, calls are not counted per day.
- **Tokens** are counted by the McpHub client for `mcphub_call`, `mcphub_batch` and what `mcphub_run` returns, per day in `client-usage-stats.json`. They start with this version: older days show calls only. An agent connected to the daemon without the bundled client is counted in calls, not in tokens. Text is estimated at 4 UTF-8 bytes per token and images by their pixels, likely 15% to 50% under the real count on Claude models.
- **Cost** is each result counted once at the input price you chose (`settings.stats.inputPricePerMTok`, dollars per million tokens; the list in the page holds prices read on Anthropic's pricing page when this version was written, and you can type another price). A result stays in the conversation and is read again at each turn, and McpHub does not see the rest of the conversation: the real cost is higher. Nothing is shown in dollars until you choose.
- **Kept out** is what McpHub cut from results before the agent saw them, plus the tool catalog the agent did not load, per conversation (counted at each `mcphub_bootstrap`) and at today's catalog size.

`GET /api/stats` returns the same data per day and per server.

---

## 📚 Library

The **Library** tab of the dashboard is the official [MCP Registry](https://registry.modelcontextprotocol.io) inside McpHub: search thousands of servers, read a trust score, click **Add**.

- **Search runs locally.** The first time you open the Library, McpHub downloads the catalog once in the background (the popular servers from the [GitHub MCP Registry](https://github.com/mcp) come first, in a few seconds; the full official catalog follows) into `~/.McpHub/registry-cache/`. After that, it only fetches what changed, at most once a day. Search is instant and works offline.
- **Zero weight for your agent.** The catalog lives in the dashboard and on disk. It adds no tool definition to the agent's context and nothing stays in memory between searches.
- **Trust score before you install** (0 to 100), with the detail of every point:
  - verified publisher: the registry checks the namespace (a GitHub account or a DNS domain), McpHub checks that it publishes its own code;
  - popularity and activity: GitHub stars, last update, archived repositories;
  - permission scan: secrets requested, plain HTTP endpoints, privileged Docker options, bundle integrity hash, unpinned versions, and what the server can do (run commands, touch files, a browser, payments...).
- **One-click add** for every kind of server: remote (Streamable HTTP), npm (`npx`), Python (`uvx`), Docker, .NET (`dnx`) and `.mcpb` bundles (downloaded, SHA-256 checked, extracted outside `~/.McpHub`).
- **Secrets go to the Keychain**, never to `config.json`. A secret you already have (`GITHUB_TOKEN`...) is reused.
- **Remote servers sign in with McpHub's native OAuth** (one click on *Sign in*), tokens in the Keychain.
- **New servers inherit every guard**: shield sandbox for local code (Docker keeps its container), tool pinning and description scan on first contact, quarantine on change, audit log, permissions and profiles.

From the terminal: `McpHub registry search postgres`, `McpHub registry info NAME`, `McpHub registry install NAME`, `McpHub registry sync`.

### Your agent installs what it needs

No new tool is added for this (about 30 tokens in total). When `mcphub_search` finds nothing, the agent can call:

```text
mcphub_call  server=mcphub  tool=registry_search   arguments={"query": "postgres"}
mcphub_call  server=mcphub  tool=registry_install  arguments={"name": "io.github.acme/postgres-mcp"}
```

The server is installed with the same guards, its tools are indexed right away, and the call is audited. An agent never handles secrets: when a server needs one, the agent asks you to finish in the dashboard. Control it in `settings.registry`:

```json
"registry": { "agentInstall": "trusted", "minTrust": 60 }
```

`agentInstall`: `"trusted"` (default, only servers whose trust score reaches `minTrust`), `"any"` or `"off"`.

### Your agent manages your servers

The agent can also list, add, remove, enable and disable servers in `~/.McpHub/config.json`, without you editing the file:

```text
mcphub_call  server=mcphub  tool=servers_list
mcphub_call  server=mcphub  tool=server_disable  arguments={"name": "cloudflare", "revision": "<from servers_list>"}
mcphub_call  server=mcphub  tool=server_add      arguments={"name": "weather", "command": "npx", "args": ["-y", "weather-mcp"], "env": {"WEATHER_TOKEN": "${WEATHER_TOKEN}"}}
mcphub_call  server=mcphub  tool=server_add      arguments={"name": "linear", "url": "https://mcp.linear.app/mcp", "auth": "oauth"}
mcphub_call  server=mcphub  tool=server_remove   arguments={"name": "weather"}
```

- **Confirmation**: `server_add`, `server_remove` and `server_enable` ask you first (native window, or token depending on `confirmVia`). `server_disable` and `servers_list` don't. A rule in `settings.permissions` with `"server": "mcphub"` overrides this.
- **No secrets**: a value that looks like a secret is refused, and a secret field (`*_TOKEN`, `*_KEY`, `Authorization`, `--password`...) only accepts a `${NAME}` reference. You store the value with `McpHub vault set NAME`.
- **Safe writes**: each change saves the previous file in `~/.McpHub/backups/` (last 20 kept). It is refused if the file changed since `servers_list` (`revision`) or during the write.
- **Local commands** run in the `shield` sandbox by default, and an agent cannot turn the sandbox off.
- **Client accounts**: always refused from a tenant folder. A server used by a client account can't be removed or disabled by an agent.
- Every call is written to the audit log (`admin/<tool>`).

---

## 🐧 Linux servers and sync

McpHub runs the same way on a Linux server, for example next to an agent running on a VPS:

```bash
curl -fsSL https://raw.githubusercontent.com/Soflutionltd/McpHub/main/get.sh | bash
sudo apt install bubblewrap   # sandbox
McpHub install                # systemd --user service
```

- **Sandbox with bubblewrap**: same policy as on macOS. Every secret folder (`~/.ssh`, `~/.aws`, `~/.McpHub`...) is replaced by an empty folder in memory, every secret file by an empty file; `strict` mode makes the whole system read-only except temporary folders, caches and `allowWrite`.
- **Secrets** in `~/.McpHub/secrets.env`, mode 600, hidden from sandboxed servers. `McpHub vault set NAME` works the same. The file is not encrypted: it is protected by its permissions only.
- **On Windows**, secrets live in `secrets.dpapi` in the McpHub folder, encrypted by Windows with your session (DPAPI, the equivalent of the macOS Keychain): no passphrase, and another account on the machine, a copied disk or a backup cannot read it. This holds for your own vault and for each client account's. A `secrets.env` left by an earlier version is encrypted into it at the next start, read back, then deleted. If Windows can no longer decrypt the file (an administrator reset your password, or the profile was rebuilt), McpHub says so and changes nothing: import your secrets again (`McpHub sync import FILE --secrets`) or set them again with `McpHub vault set NAME`.

**Move your setup from one machine to another without any plaintext secret:**

```bash
McpHub sync export mcphub.sync.json --secrets   # on the Mac
McpHub sync import mcphub.sync.json --secrets   # on the server
```

The export is a portable `config.json`: every secret is a `${NAME}` reference (plain values that look like tokens are taken out of the copy), and home paths become `${HOME}/...`. With `--secrets`, the values travel too, encrypted with a passphrase (scrypt, then ChaCha20-Poly1305). Without the passphrase the file only reveals secret names. On import, servers whose program is missing on that machine are imported disabled, and decrypted secrets go to the Keychain (macOS) or `secrets.env` (Linux). For scripts, set `MCPHUB_SYNC_PASSPHRASE`.

---

## ⚙️ Configuration

Everything lives in `~/.McpHub/config.json` and is hot-reloaded while the daemon runs.

```json
{
  "servers": {
    "supabase": {
      "command": "npx",
      "args": ["-y", "@supabase/mcp-server-supabase"],
      "env": { "SUPABASE_ACCESS_TOKEN": "${SUPABASE_ACCESS_TOKEN}" },
      "tools": { "exclude": ["delete_*", "pause_project"] },
      "toolDescriptions": { "list_projects": "List my Supabase projects" }
    },
    "github": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"], "readOnly": true },
    "sentry": { "url": "https://mcp.sentry.dev/mcp" }
  },
  "settings": {
    "mode": "discover",
    "sandbox": "shield",
    "toolSecurity": { "pinning": "block", "scan": "block", "newTools": "block" },
    "permissions": { "default": "allow", "rules": [] },
    "profiles": {
      "cursor": { "servers": ["supabase", "git*"], "excludeTools": ["supabase/execute_sql"] },
      "review": { "readOnly": true }
    },
    "codeMode": { "timeoutSecs": 60, "maxCalls": 100 },
    "idleTimeout": 300
  }
}
```

Servers named in `settings.preload` (`"auto"`, `"all"` or a list) are started with the daemon and are not stopped when idle, so their next call never waits for a cold start; set `"keepPreloadedWarm": false` to let `idleTimeout` stop them too. A start that fails for a reason time does not fix (refused or expired sign-in, program not found) is reported at once instead of being tried three times.

A server that keeps state in memory (the tabs of a driven browser, a booted simulator, an open shell) loses it for every conversation when it is stopped. Give that server its own `idleTimeout`, next to its `command`: `false` never stops it for inactivity, a number of seconds replaces the global delay for it.

```json
"mcpServers": {
  "browser": { "command": "npx", "args": ["-y", "some-browser-mcp"], "idleTimeout": false }
}
```

A server can also say so itself, with no setting ([for server authors](#for-mcp-server-authors-which-project-which-conversation)). `mcphub_status` shows why a running server is spared (`keptAlive`: `idleTimeout: false`, `preloaded`, `active session` or `holds state`). A number of seconds written on a server always wins: it stops that server even if it is preloaded or says it holds state.

On macOS, a memory pressure warning allows one additional idle local server pool to stop per cleanup pass after 90 seconds of inactivity. Critical pressure allows up to two after 30 seconds. Larger resident groups go first. Frequent calls buy up to five minutes of protection from early cleanup. It skips busy, stateful, session-aware and kept-warm pools and servers with their own idle setting. Without a supported pressure signal, only ordinary idle cleanup runs.

### Response cache

McpHub can answer a repeated call from memory instead of asking the server again, but only for the tools you list in `settings.responseCache.tools`. Nothing is cached by default: a tool that only reads (`readOnlyHint`, or a name such as `get_…` or `list_…`) changes nothing, yet its answer can still go stale within seconds (a deployment status, a page that was just edited), and the agent would not know.

```json
"settings": {
  "responseCache": {
    "ttlSecs": 60,
    "tools": [
      "docs__resolve-library-id",
      { "server": "docs", "tool": "get-page", "ttlSecs": 900 }
    ]
  }
}
```

- An entry is `"server__tool"`, or an object with `server`, `tool` and an optional `ttlSecs` of its own (1 to 3600 seconds). Names are exact: no wildcard.
- `ttlSecs` (default 60, at most 3600) applies to the entries without their own; `0` turns the cache off.
- An answer is reused only for the same server, tool, arguments and project folder, and never across client accounts. A cached answer carries `"_cache": { "hit": true, "age_ms": … }`, and `bypass_cache: true` on `mcphub_call` forces a real call.
- Any call on the same server that is not a read drops that server's cached answers, so a write followed by a read sees the write. Errors are never cached.
- A listed tool is still not cached when its server declares `readOnlyHint: false` or when its name looks like a write (`create`, `update`, `delete`, `execute`…).
- To also coalesce simultaneous reads, explicitly set `shareStatelessReads: true` on a listed tool object. Use only for stateless, side-effect-free reads. Each request is authorized and audited independently. Scope, live tool safety, arguments, cache generation and active server state must agree. A forced refresh never joins an outstanding read. If requests cannot be joined, the ordinary cache rules still apply.

The daemon rechecks workspace restrictions and pinned arguments through the same Rust project rules used by the client. This includes prompt, resource and relayed skill reads. Without a verified workspace, project-owned servers are unavailable on these paths. The daemon does not treat its own current directory as the user's workspace. Set `MCPHUB_FAIR_CALLS=1` on the service to opt into FIFO admission limits: four active calls per session and account, eight per account on a server, sixteen per server. Requests waiting past the configured timeout are refused before dispatch. This is off by default.

When present, `cache.coalesced_reads` in `GET /api/metrics` counts requests that joined an in-flight read, including failed exchanges. These are neither cache hits nor additional server calls and do not affect latency percentiles. The field is omitted when zero.

To choose what to list, look at the figures: `GET /api/metrics` returns, under `cache`, how many calls were answered from the cache (`served_from_cache`) and how many went to the server (`sent_to_server`), per server and per tool, since the daemon started. A tool that is called often with the same arguments, and whose answer does not change within the minute, is a good candidate. The dashboard shows the same figures per tool in Settings, under **Cached tools**, with whether each tool is in the list.

### Per-server options

| Option | Effect |
|---|---|
| `tools.include` / `tools.exclude` | glob lists of tools to expose or hide |
| `readOnly: true` | only tools that read (`readOnlyHint`, or a read verb such as get, list, search) |
| `toolDescriptions` | rewrite a tool description shown to agents |
| `sandbox` | `false`, `"shield"`, `"strict"` or an object (see Security) |
| `inheritEnv` | daemon variables passed to this server by name |
| `pool` | number of instances for parallel calls |
| `url`, `headers`, `auth` | remote server over HTTP (`auth`: `"oauth"` or `"none"`) |
| `intent` | one line that says what the server is for, given to agents before their first call |
| `searchAliases` | search words added to a tool whose name and description do not say what it can do |
| `routes` | agent tools (Bash commands, WebFetch, another browser…) the route guard sends to this server instead |
| `permissionRequest` | macOS only: the command McpHub runs to show the macOS permission prompt when a tool answers `macos_permission_missing:` (see below); `false` turns it off |

### macOS permission prompts for a server

Screen Recording and Accessibility can only be granted by a person, and macOS shows its prompt only when the program that needs the permission asks for it. A server running inside the daemon (often sandboxed, with no window) can only fail. When a tool's error text starts with the stable code `macos_permission_missing:`, followed by a JSON object and a sentence:

```
macos_permission_missing: {"permissions":["screen_recording","accessibility"],"program":"PhoneSimulator Helper"} Screen Recording is not allowed for PhoneSimulator Helper.
```

McpHub runs the command written in that server's own entry, so that macOS shows the real prompt:

```json
"phonesimulator": {
  "command": "/Users/me/.local/bin/phonesimulator",
  "args": ["mcp"],
  "permissionRequest": { "command": ["phonesimulator", "helper", "request"] }
}
```

- A server whose command is `phonesimulator` gets `phonesimulator helper request` without writing anything; `"permissionRequest": false` turns it off. Other servers get nothing unless their entry says so.
- A program written without a folder that has the same name as the server's own command is run from that command's path (the daemon does not have a terminal's `PATH`).
- Only the command from the config is ever run: nothing in the error text (program, permissions, any path or command it contains) is executed. The JSON only names the program and permissions in the note. No shell, no input, its own process group; McpHub waits up to 15 seconds for it to finish and stops it after 3 minutes.
- At most once every 10 minutes per server: a loop of calls never stacks prompts.
- On macOS only. Elsewhere the error is returned unchanged.
- The agent always gets the original error, followed by a note: macOS was asked to show the prompt for the program and the person must click Allow then retry; or the prompt was already requested a moment ago; or the command failed, with the reason; or no command is configured for this server. When the JSON after the code cannot be read, the command still runs and the note says so. This applies to `mcphub_call`, every call of `mcphub_batch` and the calls made inside `mcphub_run` scripts.

### Telling agents what a server is for

Behind McpHub an agent sees a handful of generic tools. Nothing in its context says that one of your servers publishes an app, crawls a site or reads a database, so it reaches for a built-in web tool or a CLI, or concludes that the capability is missing. Two optional fields on a server's entry tell it:

```json
"mcpServers": {
  "store": {
    "command": "npx",
    "args": ["-y", "some-store-mcp"],
    "intent": "App Store Connect: apps, versions, screenshots, builds, review",
    "searchAliases": { "api_request": "upload screenshots submit version review pricing" }
  }
}
```

- `intent` is one line, 100 characters at most. The McpHub client builds a routing table from these lines (`server: intent` for each server that has one, then the names of the others) and gives it to the agent before its first call: in the server instructions, which Claude Code shows in every conversation, and for the other clients at the end of the `mcphub_call` description. Only the servers the rules of the current project open are listed (`projects.json`: allowed servers, client accounts), as the client reads them in its files: a profile is not read, and a server waiting for a client account's secret can be named. The daemon stays the authority on every call. Each of these two texts stays under 2,000 bytes with the table in it: when it does not fit, the most-called servers keep only their name (agents already find those), then names give way to a count. `mcphub_savings` counts the table on McpHub's side.
- `mcphub_search` returns, with its first page, the server whose `intent` fits the request and the server its results point to, each with the names of all its tools (`servers`): one search shows what a server can do. A server with too many names for 900 characters gives the best matches first and says how many are left out. A server the caller cannot see (profile, client account) is never described.
- `searchAliases` adds search words to a tool, for a generic one (`api_request`, `run`) that neither its name nor its description brings up: the words are indexed with the tool and never shown.

A server without `intent` is still named in the table. The daemon applies both fields when the file changes, without restarting any server; the client reads `intent` when it starts, so the table changes with the next conversation.

### Route guard

A hint is something the model may or may not read. The route guard is not: it is a Claude Code `PreToolUse` hook, served by the McpHub binary, that refuses a call one of your servers is meant to handle and tells the agent exactly what to call instead. Declare `routes` on the server's entry:

```json
"mcpServers": {
  "cf-orchestrator": {
    "command": "cf-orchestrator",
    "routes": [
      { "tool": "Bash", "match": "wrangler\\s+(deploy|pages)", "use": "deploy", "why": "Deploys are isolated per project." }
    ]
  },
  "depsonar": {
    "command": "depsonar",
    "routes": [{ "tool": "Bash", "match": "(npm|pnpm)\\s+(outdated|audit)", "use": "depsonar_check" }]
  },
  "rocketwright": {
    "command": "rocketwright",
    "routes": [
      { "tool": "mcp__claude-in-chrome__*", "use": "fl_open", "why": "Your signed-in browser." },
      { "tool": "mcp__McpHub__mcphub_call", "match": "^chrome-research/", "use": "fl_open" }
    ]
  }
}
```

Then install the hook once: `McpHub hook install` (it writes `~/.claude/settings.json`; `--settings FILE` for another file). On a match the agent reads, for example: `[McpHub route] Use the McpHub server cf-orchestrator for this: mcphub_call {"server":"cf-orchestrator","tool":"deploy"}. Deploys are isolated per project. If that server returned an error, report the error to the user and fix it; do not work around it with another tool.`

- `tool` is a Claude Code tool name; `*` stands for any characters (`mcp__claude-in-chrome__*`). Required.
- `match` is a regular expression in the syntax of the Rust [`regex`](https://docs.rs/regex/latest/regex/#syntax) crate: no lookaround and no backreferences, `(?i)` for case-insensitive. Optional: a route without `match` refuses every call of that tool.
- `use` is the tool of this server to call instead (optional: without it the agent is told to search the server); `why` is one more line for the agent (200 characters at most).
- What `match` reads depends on the tool. **Bash**, **Monitor** and **PowerShell**: each command of the line, split on `&&`, `||`, `;`, `|`, `&` and new lines outside quotes, read **from its start**: the expression must match at the beginning of the command, after `VAR=x` assignments, the prefixes `env`, `sudo`, `time`, `timeout N`, `nice`, `nohup`, `command`, `exec`, `npx`, `bunx`, `pnpx`, `pnpm dlx`, `pnpm exec`, `yarn dlx`, `npm exec`, `bun x` (and their options) and the shell keywords `then`, `do`, `else`, `elif`, `!`, `{`, `(`, with the program's path reduced to its name. So `cd site && npx wrangler deploy` is caught, while `git commit -m "wrangler deploy"`, `echo "wrangler deploy"` and the body of a here-document (`<<'EOF'`) are not; `which X`, `command -v X` and `type X` never match. The text given to `bash -c`, `sh -c`, `zsh -c` and `eval`, and the inside of `$(…)` and backquotes, are read as command lines in turn (best effort; `pnpm <script>` is not looked into). Variable assignments (`NAME=value`: the value, the whole word, and a command made only of assignments) are matched anywhere in their text, so a route on `\\.cf-orchestrator/projects\\.json` catches `f=~/.cf-orchestrator/projects.json; jq . "$f"`; a value holding a space is text (a message, a command kept for later) and is never matched. **WebFetch**: the URL. **WebSearch**: the query. **Agent** (subagents): `subagent_type`, to catch a `web-fetch` subagent. **`mcp__McpHub__mcphub_call`**: `server/tool`; `mcphub_batch`: each `server/tool` of `calls`; `mcphub_run`: each `call('server', 'tool'` written literally in the script; a call to the route's own server is never refused. **Any other tool**: its `url` field, otherwise its input as compact JSON.
- A disabled server never triggers, nor one the project of the agent's folder cannot see (`projects.json`: `allowedServers`, `ownedServers`, client accounts).
- The hook reads `config.json` itself (no daemon round trip): about 4 ms per call, process start included. A config it cannot read, or any other error, never blocks the agent: the call goes through and one line goes to stderr. A rule with an invalid expression is refused when the config loads, with the server named. Set `MCPHUB_ROUTE_GUARD=0` in the environment to turn the guard off.
- `McpHub hook status` says whether it is installed and lists the active routes with their mode; `McpHub hook uninstall` removes only its own entry; `McpHub doctor` checks it. Installing merges with your other hooks, keeps the order of your settings, saves a copy next to the file first (`settings.json.avant-mcphub-hook-*`, only the latest one is kept), writes through a symbolic link to its target (the link stays) and does nothing the second time. The hook runs for `Bash`, `Monitor`, `PowerShell`, `WebFetch`, `WebSearch`, `Agent`, McpHub's `mcphub_call`, `mcphub_batch` and `mcphub_run`, and the `claude-in-chrome`, `Claude_Browser` and `computer-use` tools; routes decide first.

**Without a route, the hub's own search decides.** A call no route names is read against a built-in table of what common commands are for, in plain words and naming no server: `xcrun simctl io booted screenshot` is "iOS simulator screenshot", `npm outdated` "outdated dependencies", `curl https://api.stripe.com/...` "Stripe", a WebSearch "web search", a WebFetch "read web page". The hook asks the running daemon (`GET /api/route-hint`, the same search as `mcphub_search`, on `127.0.0.1` with the dashboard token) which connected server does that job, among those the project of the agent's folder can see, and acts on how sure the answer is:

- **Sure**: the best server's tool holds every word of the need, and every other server close to it does too (two servers doing the same job count as sure; common words that many tools share do not). The call is refused once, naming the server and its tool (and a second one when two do the job), with `[McpHub route]` first. The agent can run the same command again: it then goes through. One refusal per conversation and need, remembered for a day in `route-notes.json` in McpHub's folder.
- **Likely** (most of the words), or sure on a need where a command often has a plain local purpose (a `curl` on any URL, a page fetch): the call goes through with a note naming the server, once per conversation and need.
- Otherwise, or when the daemon is not running or does not answer within 1.5 seconds: nothing, the call goes through.

Keep `routes` for what must never go elsewhere (deploys, pages behind your sign-in): a route refuses every time, the search refuses once.

#### Guardrail modes

Every route is a guardrail with a mode, like Claude Code's permission modes:

- `auto` (the default): the call is refused and the agent is sent to the server, as above.
- `ask`: the call waits for your OK in Claude Code's own permission prompt, which shows even in a mode that skips prompts; where nobody can be asked, it is refused.
- `off`: the call goes through.

Set one on a route (`"mode": "ask"`), or for every route without one in `settings.routeGuard`, with the switch of the automatic second pass:

```json
"settings": { "routeGuard": { "mode": "auto", "engine": true } }
```

Nothing written means `auto` everywhere and the second pass on. When several routes name the same call, the strictest mode wins. A new install has no routes and no hook: guardrails are added case by case.

McpHub knows no guardrail of its own: each one belongs to a server. **Settings > Guardrails** holds only what applies to all of them (the default mode and the automatic second pass) and lists the servers that have guardrails. A server's guardrails are in its own settings (click the server): the ones it brings under one Apply switch (their modes are set in the server itself), and the ones you added, each with its mode and one for all of them: what each one stops in plain words (the expression under Details) and where it sends the agent. A banner stays at the top of every page while any guardrail is below `auto` or the second pass is off.

A server's settings also add, edit and remove its guardrails: **Add a guardrail** asks for the server the agent is sent to, the agent tool watched (`Bash`, `WebFetch`, a `*` pattern…), the expression, the server's tool to call instead and the reason shown to the agent; each guardrail has **Edit** and **Delete** under Details. Each one is checked as the hook will read it before it is saved, and a guardrail that already exists on the same tool and expression is refused. Changing only where a guardrail sends the agent, or why, is applied at once; changing what an active guardrail watches, or removing it, counts as weakening it (below). Only the dashboard page can do this: the MCP tools can change a mode, never a rule.

#### Guardrails a server brings

A server can ship its own guardrails and let its users set them in its own settings, the way a browser extension has its own options page. McpHub stays generic: it knows nothing of any server's rules in advance and shows no button tied to one of them. The server lists them in its `initialize` answer, under an experimental capability:

```json
{
  "capabilities": {
    "tools": {},
    "experimental": {
      "com.soflution.mcphub/guardrails": {
        "routes": [
          { "tool": "Bash", "match": "^xcrun\\s+simctl\\b", "use": "sim_device", "why": "The simulator is driven through this server.", "mode": "auto" }
        ]
      }
    }
  }
}
```

Each rule takes `tool`, `match`, `use`, `why` and an optional `mode` (`auto`, `ask` or `off`; absent: the default mode), the one its user chose in the server's own settings. At most 50 rules; a rule on every call of every tool is refused. When its user changes them while it runs, the server sends the whole list again in a `notifications/com.soflution.mcphub/guardrails` notification with the same `{ "routes": [...] }`.

McpHub writes the list into the server's entry of `config.json`, each rule marked `"from": "server"`, exactly as the server gives it: a rule it no longer lists goes. A server never changes a rule you wrote: when it brings one on the same tool and expression as yours, yours stays and its own is left out. A notification without a `routes` list changes nothing. The server's settings in McpHub show these rules read-only, under one generic switch, **Apply** or **Don't apply** (`"serverGuardrails": false`), so a server you do not trust cannot steer your agent. Turning a server's guardrails off counts as weakening them (below). The rules you add yourself to a server keep their own mode and buttons. Other MCP clients ignore the capability.

Making a guardrail stronger is applied at once. Making one weaker (`auto` → `ask` → `off`, the second pass off), or disabling, removing or renaming a server whose guardrails run, needs the owner of the machine: on macOS, Touch ID or else the session password (LocalAuthentication, `deviceOwnerAuthentication`). An agent can only ask, with `mcphub_call` on server `mcphub`: `guardrails_list` gives each guardrail's id, `guardrail_set {target: <id> | "server:<name>" | "trust:<name>" | "all" | "engine", mode: "auto" | "ask" | "off" | "default"}` asks for the change (`trust:<name>`: whether the guardrails a server brings are applied), which is written only once the owner confirms. Where the system offers no owner check (Windows and Linux for now, or a Mac without a session password), an agent's request is refused, and only the dashboard page can weaken a guardrail, through McpHub's confirmation window. Every change, granted or refused, is written to the audit log. A refusal names the guardrail's id, so an agent stuck without an allowed path can tell you which one to look at.

This holds for every change made through McpHub (its tools, its dashboard and API). It does not stop an agent that can run shell commands or edit files from rewriting `config.json` itself, from setting `MCPHUB_ROUTE_GUARD=0`, or from writing an invalid `settings.routeGuard`, which the hook treats like any unreadable config: every call goes through. Keep Claude Code's own permissions on writes to `~/.McpHub` for that.

### Profiles per client

Profiles decide what each client may see and call: `servers` and `excludeServers` (globs), `excludeTools` (`"server/tool"` globs) and `readOnly`. Select one with `http://127.0.0.1:24680/mcp/<profile>`, `/sse?profile=<profile>`, or `MCPHUB_PROFILE=<profile>` in stdio mode.

### Modes

- `discover` (default): the agent sees `mcphub_search`, `mcphub_call` and `mcphub_run`.
- `passthrough`: every tool is exposed directly as `server__tool` (full visibility, higher token cost).

---

### 🔒 Privacy and usage reports

Once a day the daemon sends an anonymous report: counts of calls, errors, cache hits, refusals and average duration per well-known public server (every other server pooled as `other`), the McpHub version, OS, a random id and crash locations in McpHub's code. Never arguments, results, prompts, paths, names or error text. Nothing is sent until 24 hours after the notice the daemon prints the first time. `McpHub telemetry show` prints the exact next report; `McpHub telemetry off`, the dashboard switch, `"telemetry": false` in the settings, or `MCPHUB_TELEMETRY=0` / `DO_NOT_TRACK=1` in the daemon's environment (not just your shell) turn it off. Every field, the retention (13 months) and the receiver are in [PRIVACY.md](PRIVACY.md).

## 🧰 CLI

```bash
McpHub serve              # HTTP daemon (Streamable HTTP /mcp, SSE /sse, dashboard)
McpHub stdio              # stdio mode for editors that spawn the process
McpHub install            # start at login · McpHub uninstall
McpHub generate           # start every server and index its tools
McpHub status | doctor    # configuration, cache and health diagnostics
McpHub search "send email"
McpHub dashboard          # open the dashboard (one-time link)
McpHub logs               # follow the daemon log
McpHub add                # interactive server wizard
McpHub vault ...          # Keychain secrets: status, list, set, get, rm, migrate (--tenant ID)
McpHub tenant ...         # client accounts: add ID --dir DIR, list, check ID, rm ID
McpHub registry ...       # Library: search, info, install, uninstall, sync
McpHub sync ...           # export / import to another machine, secrets encrypted
McpHub oauth ...          # remote servers: status, login, logout, migrate (--tenant ID)
McpHub remote ...         # remote access: status, enable --tunnel|--relay, allow, allow-tool, deny, clients, revoke, approve
McpHub pins ...           # tool pinning: status, approve, reset, scan
McpHub sandbox [show S]   # server isolation
McpHub policy test S T    # which permission applies
McpHub audit --tail 50    # recent calls (--tenant ID, --agent NAME)
McpHub hook ...           # route guard for Claude Code: install, uninstall, status
McpHub agents ...         # your rules, skills and plugins: setup, sync, cost, move, uninstall, update-skills ...
McpHub update [--check]   # install the latest signed release now (automatic otherwise)
McpHub telemetry ...      # anonymous usage reports: status, show, on, off, reset-id
McpHub version | help
```

<details>
<summary><b>Publishing a release (maintainers)</b></summary>

Bump `version` in `Cargo.toml`, merge, then push the tag `vX.Y.Z` (only admins can create `v*` tags). The `Release` workflow builds every binary, signs and notarizes the macOS ones, bundles the client, signs `latest.json` and publishes; the `MCP Registry` workflow then builds the Claude Desktop extension from `.mcp/`, attaches it and publishes to the MCP Registry. Its secrets live in the `release` environment, reachable only from `v*` tags; the signing key and the certificate are also kept in 1Password (`scripts/ci-signing-secrets.sh` refreshes the certificate when it is renewed).

Something wrong with a version already out?

```bash
gh workflow run release.yml --ref vX.Y.Z -f action=pause    # nobody else receives it
gh workflow run release.yml --ref vX.Y.Z -f action=resume   # back to the gradual rollout
gh workflow run release.yml --ref vX.Y.Z -f action=full     # everyone now (urgent fix)
```

Installations never go back to an older version: to undo a release, publish a fixed one with a higher number.

</details>

### Your rules, skills and plugins

`McpHub agents setup` creates one folder for your own rules (`rules/AGENTS.md`), skills (`skills/<name>/SKILL.md`), third-party skills (`vendor/`) and plugins (`plugins/`), and wires it into the tools you use (Claude Code, Cursor, Codex, Gemini CLI and others): links, a rules import, generated copies of the rules, and a Claude Code plugin marketplace. Not every tool reads all of it: see "What each tool receives" below. The folder is, in this order: `MCPHUB_AGENTS_DIR`; `~/.McpHub/agents` when it exists; `~/.MemoryPilot/agents` when only that one exists (where MemoryPilot used to keep it, and still syncs it at each session start); `~/.McpHub/agents` on a new install. Its state (update settings, state and logs) lives in `~/.McpHub/agents-state/`, or under `~/.MemoryPilot/` while the folder is there.

You do not need a terminal for that: the Skills, Rules, Plugins and Enforced settings tabs of the dashboard carry a **Connected tools** list. It shows the tools that are connected, the ones found on this machine with a Connect button, and the other tools McpHub knows (Claude Code, Cursor, Codex, Gemini CLI, VS Code Copilot, Windsurf, OpenCode, Cline, Roo Code), which can be connected ahead of their installation. The first Connect creates the folder, exactly as `agents setup --tools <tool>` does. Disconnect asks first, then removes what McpHub added to that tool (rules, skill links, plugins it installed, enforced settings it wrote) as `agents uninstall --tools <tool>` does; your folder and what the tool had before stay, a skill link you had made yourself included (the result lists it as kept). Both commands take `--json`.

**What each tool receives.** McpHub knows what it wrote, not what a tool loaded. For each connected tool and each kind of content, `agents setup`, `agents list-tools`, `GET /api/agents/status` (`tools[].contents`) and the Connected tools list say where it stands: written where the tool's documentation says it reads, written but not guaranteed to be read (with the reason and what to do), not supported, or not written. Nothing is ever reported as verified.

| Tool | Rules | Skills | Plugins |
|---|---|---|---|
| Claude Code | A line in `~/.claude/CLAUDE.md` imports your rules ([documented](https://code.claude.com/docs/en/memory)). Accept the external-import prompt if a project shows one. | Links in `~/.claude/skills` ([documented](https://code.claude.com/docs/en/skills)) | Installed with `claude plugin install` |
| Codex | Block in `~/.codex/AGENTS.md` ([documented](https://developers.openai.com/codex/guides/agents-md)). Codex stops at 32 KiB of instructions by default: McpHub says so when the file is larger. | Links in `~/.agents/skills` ([documented](https://developers.openai.com/codex/skills)) | Not delivered |
| Gemini CLI | Block in `~/.gemini/GEMINI.md` ([documented](https://geminicli.com/docs/cli/gemini-md)). Not an `@import`: Gemini CLI refuses an import that leaves `~/.gemini`. It reads a word starting with `@` outside code as an import, so keep such words between backticks. | Links in `~/.agents/skills` ([documented](https://geminicli.com/docs/cli/skills)) | Not delivered |
| Windsurf / Devin | Block in `~/.config/devin/AGENTS.md` ([documented](https://docs.devin.ai/cli/extensibility/rules)) for Devin CLI and Devin Desktop. Devin also reads `~/.claude/CLAUDE.md`; its documentation does not say whether it follows the import McpHub puts there, so with Claude Code connected the rules may arrive twice. The legacy Cascade agent is not covered. | Links in `~/.agents/skills` ([documented](https://docs.devin.ai/cli/extensibility/skills/overview)) | Not delivered |
| OpenCode | Your rules file in `instructions` of `~/.config/opencode/opencode.json` ([documented](https://opencode.ai/docs/rules)) | Links in `~/.agents/skills` ([documented](https://opencode.ai/docs/skills)) | Not delivered |
| Cline | Link in `~/Documents/Cline/Rules` ([documented folder](https://docs.cline.bot/customization/cline-rules)); check that it shows in the Rules panel | Links in `~/.agents/skills` ([documented](https://docs.cline.bot/getting-started/config)) | Not delivered |
| Roo Code | Link in `~/.roo/rules` ([documented](https://docs.roocode.com/features/custom-instructions), links included) | Links in `~/.agents/skills` ([documented](https://docs.roocode.com/features/skills), links included) | Not delivered |
| Cursor | **Not guaranteed.** McpHub writes `~/.cursor/rules/agents.mdc`, which Cursor [documents](https://cursor.com/docs/rules) for self-hosted workers only. In the editor, personal rules live in its settings: paste them in Customize → Rules → User Rules. | Links in `~/.agents/skills`, or those of `~/.claude/skills` when Claude Code is connected ([documented](https://cursor.com/docs/skills)) | **Not guaranteed.** With Claude Code connected, McpHub relies on Cursor importing Claude Code plugins. Without it, it links the plugin's `cursor/` variant into `~/.cursor/plugins/local`, and Cursor [says](https://cursor.com/docs/plugins) it skips a link that points outside that folder. |
| VS Code Copilot | **Not guaranteed.** `~/.copilot/copilot-instructions.md` is read by Copilot CLI and the Copilot harness, not by the Local chat of VS Code, which keeps user instructions in the VS Code profile ([reference](https://code.visualstudio.com/docs/agents/reference/custom-instructions-reference)). | Links in `~/.agents/skills` ([documented](https://code.visualstudio.com/docs/agents/reference/agent-skills-reference)) | Not delivered |

Notes on this table:

- "Not delivered" for plugins: McpHub installs plugins in Claude Code and Cursor only. Elsewhere, the skills of each plugin are linked as skills in `~/.agents/skills`, whether or not the plugin has a Cursor variant, and the rest of the plugin is not delivered. Cursor reads `~/.agents/skills` too: when another tool needs those links and Cursor already has the plugin (from Claude Code, or as its `cursor/` variant), Cursor may list the plugin's skills twice, and its state says so. With Cursor alone, or Cursor and Claude Code, nothing is listed twice.
- **What disappears is put back, what you changed is left alone.** Every sync checks that what McpHub wrote is still there: a skill link, a rules block, an import line or a generated file that is gone (the tool was reinstalled, a configuration was restored) comes back at that pass, even when your rules and skills did not change. A link someone pointed elsewhere, or a block or file edited by hand, is never overwritten: the sync result names it once, McpHub stops tracking it, and the tool's state shows what is not delivered. A Claude Code plugin you uninstalled is not reinstalled by this check.
- **While the folder is at `~/.MemoryPilot/agents`**, MemoryPilot syncs it too, with its own wiring. McpHub keeps that wiring there (an `@import` for Gemini CLI, no rules for Devin, no skill link for a plugin that has a Cursor variant) so the two do not undo each other, and the state of those tools says so. `McpHub agents move` brings the wiring of this table.
- Skills are links to folders. Claude Code, Codex and Roo Code document that they follow such links; the other tools document the folder, not the links.
- **Windows:** where this table says "link", McpHub writes a folder junction instead of a symbolic link, because a junction needs neither administrator rights nor developer mode. Skills and the Cursor plugin variant are delivered that way. A junction only works on a local NTFS disk: when the tool's folder or your agents folder is on a network share (a mapped drive included) or on a disk that is not NTFS, the link is not created, nothing is left behind, and the sync result says why. A junction cannot point to a file, so Cline and Roo Code receive a generated copy of your rules, refreshed at each sync: edit your rules file, not the copy. Removing a junction (disconnecting a tool, `agents uninstall`) never touches the folder it points to. The tools' documentation speaks of symbolic links, not junctions, and McpHub has not been tried with each tool on Windows: check that your skills show up in the tool.
- A session that is already open keeps the rules it loaded when it started: restart it after a change. Claude Code and Codex say they notice new or edited skills on their own; restart the other tools to be sure.

**What it costs at the start of every conversation.** Every tool loads your rules file in full when a conversation starts, and the name and description of every skill; the body of a skill is loaded only when the skill is used. `McpHub agents cost` (`--json` for one JSON document), `GET /api/agents/status` (`cost`) and the Skills and Rules tabs of the dashboard show what that adds up to:

```bash
McpHub agents cost
```

- **Per skill**, most expensive first: characters and estimated tokens of what is loaded at startup (name, `description` and `when_to_use`), the characters past 1,536 that Claude Code cuts from the listing, and the size of the body, shown apart.
- **Rules:** characters and estimated tokens of `rules/AGENTS.md`, and its share of the 32 KiB that Codex reads of `AGENTS.md` instructions ([`project_doc_max_bytes`](https://developers.openai.com/codex/guides/agents-md)).
- **Against the listing budget**, for a 200,000, a 400,000 and a 1,000,000 token context window (the two windows of Claude models in Claude Code, and the window of the GPT-5 models of Codex): [Claude Code](https://code.claude.com/docs/en/skills) gives the skill listing 1% of the context window, then drops the descriptions of the skills you invoke least and keeps every name; [Codex](https://learn.chatgpt.com/docs/build-skills) gives it 2%, or 8,000 characters when it does not know the window, then shortens descriptions. For every other tool: no documented budget, so no figure.
- **Findings:** descriptions that Claude Code cuts, descriptions above the 1,024 characters of the [Agent Skills specification](https://agentskills.io/specification), skills without a description, skills that share a name, and descriptions that are nearly identical (80% of their words in common).

Every token figure is an **estimate**, never a measurement: 4 UTF-8 bytes per token, the rule McpHub uses everywhere. Claude's [glossary](https://platform.claude.com/docs/en/about-claude/glossary) gives about 3.5 English characters per token, and about 30% more tokens from Opus 4.7 on, so the real count is likely 15% to 50% higher. Characters are exact. For the real cost after the budget is applied, run `/context` in Claude Code; `/doctor` estimates the listing and names its biggest contributors. The count covers the skills of your agents folder, those of its plugins, and the skills other tools installed in `~/.claude/skills` or `~/.cursor/skills`; those are read from the catalog the last sync wrote, and one that only Cursor has is left out of the Claude Code listing. The count does not know which descriptions a tool dropped, what a project adds (its own `CLAUDE.md`, `AGENTS.md` or skills), nor your Claude Code settings: `skillListingMaxDescChars` moves the 1,536 cut, `skillListingBudgetFraction` the budget.

**Project skills: fewer descriptions where they do not help.** Past its listing budget, Claude Code drops the descriptions of the skills you invoke least, and the agent then picks from names alone. Project skills decides it for you, per project: the skills a project uses keep their full listing, the others keep only their name. It relies on a native Claude Code setting, [`skillOverrides`](https://code.claude.com/docs/en/skills), with the value `"name-only"`: the skill stays listed by name and can still be used. McpHub never writes `"off"`.

Off by default. Declare your families in `profiles.json`, in the agents folder (or in the Skills tab of the dashboard, section Project skills), then turn on **Project skills** in Settings (`"agents": { "projectSkills": true }` under `settings` in `config.json`):

```json
{
  "core": ["commit-helper"],
  "families": {
    "mobile": { "skills": ["flutter-layout", "store-listing"], "signs": ["flutter"] },
    "docs": { "skills": ["release-notes"], "files": ["docs/", "mkdocs.*"] }
  },
  "projects": {
    "/Users/you/Code/demo-app": { "force": ["docs"], "exclude": ["mobile"] }
  }
}
```

- **`core`**: skills that stay fully listed everywhere.
- **`families`**: each family lists its skills and what activates it in a project: built-in `signs` (table below) and `files`, paths relative to the root of the project where `*` stands for any characters in one name and a final `/` asks for a folder. A project can activate several families; a skill in several families stays fully listed as soon as one of them is active.
- **`projects`** (optional): per folder, families to `force` or `exclude`, or `"off": true` to leave that project alone. A folder named here is handled even when it is not one of your McpHub projects.
- A skill that is in no family and not in the core **always stays fully listed**. Without `profiles.json`, nothing is written.

| Sign | Present when the project has |
|---|---|
| `flutter` | `pubspec.yaml` |
| `sveltekit` | `svelte.config.*` |
| `node` | `package.json` |
| `rust` | `Cargo.toml` |
| `tauri` | `src-tauri/tauri.conf.json` |
| `cloudflare` | `wrangler.*` |
| `supabase` | a `supabase/` folder |
| `xcode` | `*.xcodeproj` at the root or under `ios/` |
| `gradle` | `build.gradle*` at the root or under `android/` |
| `hyperframes` | `hyperframes.json` |

McpHub only checks that these files exist: it runs nothing from the project and reads none of its files. A sign is looked for at the root of the project and in the folder you declared, then in the subfolders, up to three levels below the root, because the application of a repository often lives in `apps/web`, `mobile` or `site`. The search never enters a hidden folder (a name starting with `.`), `node_modules`, `target`, `build`, `dist`, `vendor` or `Pods`, and never follows a symbolic link. For each sign the match nearest to the root wins, and the dashboard and `agents profiles` name it: `web (because of apps/web/svelte.config.js)`. The search reads at most 1,000 folders per project; past that it keeps what it found and the project says the search stopped. The `files` of a family are only looked for at the root and in the folder you declared. When the detection gets a project wrong, `force` or `exclude` the family there: that always wins.

The `node` sign is present in almost every repository, including Flutter, Rust or documentation projects that keep a `package.json` for their tooling: do not make it the only thing that activates a family, or that family is active nearly everywhere and reduces nothing. Prefer a sign that tells the kind of project (`sveltekit`, `cloudflare`), or a file of your own.

The projects are the `workspaces` of `projects.json`, plus the folders named under `projects` in `profiles.json`. The root of a project is the root of its git repository when it has one (never your home folder): in the trial below, Claude Code applied a `settings.local.json` found there in a subfolder too, and in a git worktree of that repository.

```bash
McpHub agents profiles                       # families, projects, what each one keeps, estimated listing before and after
McpHub agents profiles show <folder>         # the families a folder activates, and the skills reduced there
McpHub agents profiles apply --dry-run       # what would be written, without writing
McpHub agents profiles apply [<folder>]      # write now (the daemon does it every two minutes)
McpHub agents profiles clear [<folder>]      # remove what McpHub wrote
```

What McpHub writes, and what it never touches:

- It writes `skillOverrides` entries in `<project root>/.claude/settings.local.json`, the file where Claude Code itself keeps your permissions for that project. It adds and removes **only the entries it wrote** (remembered in `agents-state/state/project-skills.json`). An entry that is already there, whatever its value, is yours: McpHub never changes or removes it. To keep one skill fully listed in one project, write `"that-skill": "on"` there.
- Nothing else in the file changes, byte for byte. The write is atomic, a copy of the file is kept in `agents-state/state/project-skills-backups/` before the first change, and McpHub refuses to write at the slightest doubt (invalid JSON, a `skillOverrides` that is not an object, a file or a `.claude` folder that is a symbolic link, a file that changed while it was being edited), with the reason shown in the dashboard and in `agents profiles`.
- **A file tracked by git is never modified.** When the file is neither tracked nor ignored, McpHub adds it to `.git/info/exclude` (local to your clone, never committed) and says so; it never edits the project's `.gitignore`.
- Turn the setting off, remove a project from the list or delete `profiles.json`, and McpHub takes its entries back, with the key or the file if it had created them and they are empty again.
- **Plugin skills** (`plugin:skill`) are left alone: Claude Code documents that `skillOverrides` does not affect them. Entries are matched by the **folder name** of a skill.
- **Claude Code only.** No other tool documents a per-project setting that keeps a skill listed by name without its description, so McpHub writes nothing for them: Codex can only switch a skill off for the whole user ([`[[skills.config]]`](https://developers.openai.com/codex/skills)), and Cursor scopes a skill to files from the skill's own `paths` field ([docs](https://cursor.com/docs/skills)).

A measurement, on one machine, with Claude Code 2.1.295 and `claude -p "/context"`: 111 skills listed at 16.6k tokens; with 40 of them set to `"name-only"`, 11.8k (11.5k with `"off"`, so 40 names cost about 300 tokens). In a throwaway home with 30 skills, the file McpHub wrote for a project that uses 10 of them took the Skills line from 5.5k to 3.3k tokens, in a subfolder and in a git worktree of the project as well, and left it at 5.5k in a project that activates the family. The figures McpHub shows are **estimates** (4 bytes per token) and say so: run `/context` in a session of the project for the real one. A background pass with nothing to do takes about 0.02 s of CPU and writes nothing (30 projects, 111 skills, release binary, process start included); the first pass, which wrote 30 files and asked git about 20 repositories, took 1.8 s.

#### Servers declared by a plugin

A plugin can declare MCP servers (`.mcp.json` at its root, or `mcpServers` in its manifest). Claude Code would connect each of them directly, next to McpHub, and Cursor, which imports Claude Code plugins, would list them too. By default McpHub takes the remote ones over at each sync:

- each remote server the plugin declares (an `http` or `https` address, no command to run, no `${VAR}` in the address) is added to `config.json` under its own name, **turned off**: nothing connects until you turn it on in the dashboard. Headers the plugin wrote are kept; a server without headers is set to sign in with OAuth. A server you already have (same name, or same address) is left as it is;
- Claude Code receives a copy of the plugin without those servers, kept in `plugins/.delivered/<plugin>` in the agents folder. The plugin's own folder stays exactly as its publisher wrote it, so updates and their safety check compare like with like. `plugins/.delivered/` is generated: if your agents folder is a git repository, add it to `.gitignore`.

The copy also leaves out what Claude Code could not use or what McpHub already has: a server declared without an address (a placeholder the publisher left empty), and a server McpHub already knows by name or address, even one that declares its own sign-in. Left in the plugin, and still started by Claude Code itself: servers launched by a command, addresses that contain a variable, servers on the older `sse` transport, and servers that declare their own sign-in (`oauth`, `headersHelper`) that McpHub does not have yet. While `config.json` is missing or cannot be read, nothing is taken over and plugins are delivered as written. The Cursor variant of a plugin (`cursor/`) is not rewritten. To get plugins as their publishers wrote them, servers included, turn off **Plugin servers through McpHub** in Settings (`"agents": { "pluginServersThroughHub": false }` under `settings` in `config.json`); the next sync delivers the original folders again. Servers already added to `config.json` stay there until you remove them.

`McpHub agents move` takes the folder from `~/.MemoryPilot/agents` to `~/.McpHub/agents`: it renames the folder (never copies it), moves the `agents-*` state files, repoints every link, rules import, generated copy and the Claude Code marketplace (which keeps its name, `memorypilot`, so your enabled plugins stay enabled), and leaves at the old path a small folder of links (`skills`, `vendor`, `plugins`, `rules`) so that agent sessions already open keep working. `--dry-run` shows what it would do; running it again only redoes the rewiring. Once the folder is in `~/.McpHub`, the daemon keeps your tools in sync with it: every two minutes it wires new skills and rule changes (nothing is written when nothing changed) and, when automatic updates are on, runs them once a day. Turn that off in the dashboard (Settings, "Keep tools in sync") or with `"agents": { "autoSync": false }` under `settings`.

**Enforced settings.** The same folder can hold `enforced.json`, the settings McpHub writes into a tool and keeps there, one section per tool. It reads two: the tools Claude Code is denied, and what Codex has switched off (below). These settings decide what an agent sees in that tool. What it can do through McpHub (`mcphub_call`, `mcphub_batch`, `mcphub_run`) is a separate layer: McpHub's own permissions (`settings.permissions`), checked on every call, including each call of a batch or a script.

```json
{
  "claude": {
    "deny": ["mcp__example", "WebSearch"]
  }
}
```

Each rule is copied to `permissions.deny` in the user settings of Claude Code (`~/.claude/settings.json`), where a bare tool name, an MCP server (`mcp__server`) or one of its tools (`mcp__server__tool`) removes the tool from what the agent sees. Edit the file by hand, use the Enforced settings tab of the dashboard, or the command line:

```bash
McpHub agents enforced                        # the rules and where each one stands
McpHub agents enforced add-deny mcp__example
McpHub agents enforced remove-deny mcp__example
```

`agents setup`, `agents sync` and the daemon apply the file, so a new machine gets the rules with the folder. McpHub adds and removes only its own lines in `settings.json`: nothing else in the file changes (key order, layout, final newline), the write is atomic and goes to the real file when `settings.json` is a symbolic link, and a copy of the file is kept in `agents-state/state/enforced-backups/` before the first change. A line you had already written by hand is adopted, not duplicated, and is never removed, even when you take the rule out of the list. A line McpHub added is put back if it disappears, and removed when you take the rule out of the list or run `agents uninstall`. When `settings.json` does not exist, it is created only if there is a rule to write. When it is not valid JSON, or `permissions` or `deny` is not what Claude Code expects, McpHub writes nothing to it and reports the error in the sync result. A rule that would have no effect is refused: an empty one, one already in the list, or an `mcp__` rule with parentheses, which Claude Code ignores. Enforced settings are applied from `~/.McpHub/agents` only, not while the folder is still at `~/.MemoryPilot/agents`.

The `codex` section switches off MCP servers, single tools of a server, and plugins in the user config of Codex (`~/.codex/config.toml`, or `$CODEX_HOME/config.toml`):

```json
{
  "codex": {
    "disabled_servers": ["example"],
    "disabled_tools": { "example": ["delete_item"] },
    "disabled_plugins": ["example-plugin@example-market"]
  }
}
```

| In `enforced.json` | In `config.toml` |
|---|---|
| a name in `disabled_servers` | `enabled = false` in `[mcp_servers.<name>]` |
| a tool under its server in `disabled_tools` | the tool name added to `disabled_tools` in `[mcp_servers.<server>]` |
| a `name@marketplace` in `disabled_plugins` | `enabled = false` in `[plugins."<name>@<marketplace>"]` |

```bash
McpHub agents enforced add-codex server example
McpHub agents enforced add-codex tool example delete_item
McpHub agents enforced add-codex plugin example-plugin@example-market
McpHub agents enforced remove-codex server example    # same three forms
```

The same rules hold as for Claude Code: only what McpHub wrote is undone, the rest of the file keeps its comments, order, layout and line endings byte for byte, the write is atomic and follows a symbolic link, and a copy of the file is kept before the first change. What differs:

- **Nothing is created.** McpHub only switches off a server or a plugin that `config.toml` already describes. When the table is not there, nothing is written and the setting shows as not disabled yet, with the reason; it is applied by the first sync after the table appears. Codex rejects an `mcp_servers` table that has neither `command` nor `url` ("invalid transport"), so McpHub never writes one.
- **Removing a setting puts back what was there.** McpHub remembers what it replaced: a missing `enabled` key is removed again, an `enabled = true` comes back as `true`, and a `disabled_tools` list McpHub had to create goes away with its last tool. A server, tool or plugin that was already switched off by hand is adopted and stays off when you take it out of the list.
- **It refuses rather than guess.** A file that is not valid TOML, an `enabled` that is not a boolean, a `disabled_tools` that is not a list of strings, or a table written with dotted keys (`mcp_servers.example.command = "..."`, no `[header]` line) is left untouched and reported in the sync result. Before writing, McpHub parses its own result again and checks that the one setting is the only difference.
- **It is the user config, not a policy.** Codex gives precedence to command-line overrides (`-c`), to the `.codex/config.toml` of a trusted project and to a profile file over `~/.codex/config.toml`: any of them can switch a server, a tool or a plugin back on for that run. Codex also rewrites `config.toml` itself (`codex mcp add`, trusting a project, and so on); McpHub puts a setting back at the next sync if it disappears. The built-in tools of Codex (`web_search`, `features.*`) are out of scope.

Files: `~/.McpHub/` (config, cache, pins, audit log, token, `agents/` and `agents-state/`; `~/.McpHub-<name>/` for a [named instance](#working-on-client-accounts)) and `~/Library/Logs/McpHub/<server>.stderr.log` (each server's error output).

---

## ❓ FAQ

<details>
<summary><b>Does it work with any MCP server?</b></summary>

Tools, yes: any stdio server (`command` + `args`) and any Streamable HTTP server (`url`). Tool annotations, output schemas, paginated tool lists and protocol versions up to 2025-11-25 are relayed; the 2026-07-28 revision (no `initialize`, `server/discover`) is not implemented yet. Requests a server sends back to the client, sampling and elicitation, are refused.

</details>

<details>
<summary><b>What happens when an editor restarts?</b></summary>

Nothing: the daemon keeps running, servers stay warm, and the editor reconnects to the same URL.

</details>

<details>
<summary><b>Will the sandbox break my servers?</b></summary>

`shield` only removes access to secrets and to a few programs that could escape it; regular servers keep working. Servers that need the whole machine (a shell tool like desktop-commander) are left outside by default, and any server can opt out with `"sandbox": false`.

</details>

<details>
<summary><b>Why does macOS ask for permissions after an update?</b></summary>

Keep the signing identity stable across upgrades. The official Mac build requires the same Developer ID team and code identifier for each release. Notarization does not grant privacy permissions. macOS can request access separately for different folders, responsible programs and target applications. Check the names in the prompt before allowing access.

</details>

<details>
<summary><b>How do I uninstall?</b></summary>

```bash
McpHub uninstall
rm ~/.local/bin/McpHub
rm -rf ~/.McpHub
```

Installed as an extension of the Claude desktop app: remove it in **Settings > Extensions**. On its own the extension starts no background service and changes no other app; what it stored is in `~/.McpHub`.

</details>

---

<div align="center">

<a href="https://soflution.com/"><img src="docs/assets/soflution-logo.png" width="54" alt="Soflution"/></a>

### Made with ❤️ by [Soflution](https://soflution.com/)

Which MCP server should work better with McpHub? [Tell us about your setup](https://github.com/Soflutionltd/McpHub/issues/new).

[Soflution on GitHub](https://github.com/Soflutionltd) &nbsp; · &nbsp; [@Soflutionltd on X](https://x.com/Soflutionltd) &nbsp; · &nbsp; [Website](https://soflution.com/) &nbsp; · &nbsp; [Back to downloads](#downloads)

</div>
