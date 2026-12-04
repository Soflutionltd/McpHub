# McpHub telemetry receiver

Cloudflare Worker with a D1 database that receives McpHub's anonymous daily usage reports. What
McpHub sends, and how to turn it off, is described in [PRIVACY.md](../PRIVACY.md).

## What it accepts

`POST https://telemetry.soflution.com/v1/mcphub`, `content-type: application/json`, schema
version 1 only. `src/validate.ts` refuses anything else: a body over 32 KB, an unknown key at any
level, a missing key, a number that is not a whole number between 0 and 1,000,000,000, an
operating system, architecture or agent app outside the fixed lists, a server name that is not a
short lowercase name, a crash location that looks like a path from a machine, a day that is not a
real calendar day within the last 400 days.

Answers: `204` stored, `400` invalid, `413` too large, `415` not JSON, `429` more than 20 reports
from the same id on the same day, `404` and `405` for anything else.

## What it stores

One row per random id and per day in `reports` (see `schema.sql`): the counts of the report, its
version, operating system and architecture, and the day it was received (no time of day). A
report sent again for the same day replaces the earlier one.

`post_counts` keeps how many reports an id sent on a given day, for the rate limit, for 2 days.

It never reads or stores the IP address, headers, cookies or user agent. Workers Logs are off in
`wrangler.jsonc` so Cloudflare keeps no request log for it either.

## Retention

A scheduled run every day at 03:17 UTC deletes reports whose day is more than 13 months old.

## Deploying

Deployed with cf-orchestrator only, never `wrangler deploy` by hand. `wrangler.jsonc` holds no
account id and no secret. Before the first deploy, create the D1 database `mcphub-telemetry`
(Cloudflare MCP, D1), add its `database_id` to the `d1_databases` entry (an identifier, not a
secret), and apply `schema.sql` to it. The Worker must be live before a McpHub release that sends
reports ships; until then reports fail, stay pending on each machine for at most 7 days, and are
dropped.

## Checks

```sh
pnpm install
pnpm check   # tsc --noEmit
pnpm test    # validator tests, node --test
```
