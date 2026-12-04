# Privacy and anonymous usage reports

McpHub runs on your computer. Your servers, tool calls, arguments, results, prompts, secrets and
files stay there. The only thing McpHub sends about its own use is a small anonymous report, once
a day, which you can turn off at any time. This page lists everything in it.

## What is sent

One report per complete UTC day, as one JSON object (schema version 1):

| Field | What it is |
| --- | --- |
| `schema` | Always `1`, the format version. |
| `id` | A random 64-character hex id, generated on your computer and stored in `~/.McpHub/telemetry-id`. It is not derived from your machine, your account or the id used for update rollouts. |
| `day` | The UTC day the counts cover, for example `2026-12-03`. |
| `version` | The McpHub version, for example `5.21.0`. |
| `os`, `arch` | `macos`, `linux`, `windows` or `other`; `x86_64`, `aarch64` or `other`. |
| `enabledServers` | How many servers are enabled in your configuration. A number only. |
| `servers` | For that day, per server: `calls`, `errors`, `cached` (answers served from the response cache), `denied` (calls refused by a rule or a confirmation) and `avgMs` (average duration). A server is named only when its name is one of the well-known public services listed in McpHub's brand icons (`github`, `stripe`, `supabase`…, the list is in `static/brands.js`). Every other server name is pooled under `other`, so a name you made up is never sent unless it happens to be one of those public names. Tenant suffixes (`server@client`) are removed. |
| `client` | Counters of the McpHub Node client for that day: `calls` (tool calls) and `bootstrapCalls` (conversations started). |
| `clients` | Which agent apps made calls that day, mapped to a fixed list: `claude-code`, `claude-desktop`, `cursor`, `codex`, `windsurf`, `vscode`, `zed` or `other`. Absent when none was recorded. |
| `panics` | Where McpHub crashed that day, if it did: source file of McpHub or of a library it uses, line, and count (at most 20 entries). Never the crash message. Paths from your machine are cut down to the library's own path, or to the file name. |

Example (the shape `McpHub telemetry show` prints):

```json
{
  "schema": 1,
  "id": "75a1690608552602fc87d4685786b327d0f083ee70c0f199cb9da46644daf934",
  "day": "2026-12-03",
  "version": "5.20.0",
  "os": "macos",
  "arch": "aarch64",
  "enabledServers": 45,
  "servers": {
    "github": { "calls": 12, "errors": 0, "cached": 3, "denied": 0, "avgMs": 410 },
    "supabase": { "calls": 69, "errors": 0, "cached": 0, "denied": 1, "avgMs": 411 },
    "other": { "calls": 542, "errors": 3, "cached": 0, "denied": 44, "avgMs": 2244 }
  },
  "client": { "calls": 996, "bootstrapCalls": 20 },
  "clients": ["claude-code"]
}
```

## What is never sent

Tool arguments, tool results, prompts or conversation content, file paths, working folders,
project, tenant or account names, the names of servers that are not public brands, error
messages, host names, user names, environment variables, secrets or tokens, and nothing derived
from your IP address. Before each report leaves, McpHub checks it against the list of fields above
and drops it if anything else is in it.

## When and where

- The first time the McpHub daemon starts with reports on, it writes `~/.McpHub/telemetry-notice`
  and prints one line in its log saying what is sent and how to turn it off. **Nothing is sent
  until 24 hours after that notice**, and the day of the notice itself is never reported.
- Only the main daemon (`McpHub serve`, started at login) sends reports: never `McpHub stdio`,
  never a named instance (`MCPHUB_INSTANCE`), never a development build.
- The first attempt comes 10 minutes after the daemon starts, then every 6 hours. Each complete
  day is sent once; days not sent yet wait, at most the 7 most recent, older ones are dropped. When
  the daemon finds reports off (at its start or at an attempt), every day up to that point is
  marked as never to be sent.
- Reports go by HTTPS to `https://telemetry.soflution.com/v1/mcphub`, a Cloudflare Worker run by
  Soflution (source in [`telemetry-worker/`](telemetry-worker/)). A failure is retried at the next
  attempt and never slows or affects a tool call.
- Building a report adds no work to tool calls: it is read from the audit log and the client's
  statistics file once per attempt, in the background.

## Retention

The receiver stores one row per random id and per day, with the counts above and the day it was
received. It does not store your IP address, request headers or user agent, and request logging
is off for it. Rows are deleted after 13 months.

## Turning it off

Any one of these is enough:

- `McpHub telemetry off` (writes `"telemetry": false` in the `settings` of
  `~/.McpHub/config.json`, with a backup of the previous file);
- the **Anonymous usage reports** switch in the dashboard (Settings, Protection);
- `"settings": { "telemetry": false }` in `~/.McpHub/config.json`;
- the environment variable `MCPHUB_TELEMETRY=0` (or `false`, `off`) in the daemon's environment;
- the environment variable `DO_NOT_TRACK=1` (any value other than empty or `0`) in the daemon's
  environment.

The daemon started at login (launchd, systemd) does not read your shell profile: a variable
exported in `.zshrc` reaches `McpHub telemetry status` in that terminal but not the daemon. Set it
in the service's environment (for example `launchctl setenv DO_NOT_TRACK 1`, then restart the
daemon), or use `McpHub telemetry off`, which needs nothing else.

The setting is a protected setting: only you can change it, from the dashboard page or the
command line. An agent connected to McpHub cannot turn reports back on.

`McpHub telemetry on` turns them back on. `McpHub telemetry status` and `McpHub doctor` say whether
reports are on, and if not, why.

## Seeing what is sent

- `McpHub telemetry show` prints the exact JSON of the next report.
- In the dashboard, **See what is sent** next to the switch shows the same report.
- Crash locations wait in `~/.McpHub/telemetry-panics.jsonl` (day, file, line; at most 200 lines),
  and which days were sent in `~/.McpHub/telemetry-state.json`.

## Resetting the id

`McpHub telemetry reset-id` replaces the random id with a new one. Later reports can no longer
be linked to earlier ones.
