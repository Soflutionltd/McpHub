# McpHub telemetry receiver

Cloudflare Worker with a D1 database that receives McpHub's anonymous daily usage reports. What
McpHub sends, and how to turn it off, is described in [PRIVACY.md](../PRIVACY.md).

## What it accepts

`POST https://telemetry.soflution.com/v1/mcphub`, `content-type: application/json`, schema
version 1 only. `src/validate.ts` refuses anything else: a body over 32 KB, an unknown key at any
level, a missing key, a number that is not a whole number between 0 and 1,000,000,000, an
operating system, architecture or agent app outside the fixed lists, a server name that is not
`other` or one of the public brands of `src/brands.ts`, a crash location that looks like a path from a machine, a day that is not a
real calendar day within the last 400 days.

Answers: `204` stored, `400` invalid, `413` too large, `415` not JSON, `429` more than 20 reports
from the same id on the same day, or the daily capacity reached, `404` and `405` for anything else.

### Brand allowlist

McpHub reports a server under its own name only when it is a public brand of
`static/brands.js`; every other server is counted under `other`. The Worker enforces the same
list: `src/brands.ts` is generated from `static/brands.js` by `pnpm brands`
(`scripts/brands.mjs`) and committed. `pnpm check` fails when it is out of date, and the Rust test
`le_recepteur_accepte_exactement_les_memes_marques` (in `src/telemetry.rs`) fails when it differs
from what McpHub extracts. After changing `static/brands.js`, run `pnpm brands` and deploy the
Worker before the McpHub release that ships the new brands.

### Daily capacity

Once `reports` holds 50,000 rows received on the current UTC day (`MAX_REPORTS_PER_DAY` in
`src/index.ts`), a report from an id that has no row for its day yet gets `429`; a report that
replaces its own row still passes. Made-up ids cannot grow the table past that in a day.

### Cloudflare rate limiting rule

The Worker never sees IP addresses, so the per-address limit is a Cloudflare rule on the zone
(Security, WAF, Rate limiting rules), not code:

- If incoming requests match: `http.request.uri.path eq "/v1/mcphub"` (the Free plan allows the
  path only in this expression; on Pro and above, also match `http.host`)
- Counting characteristic: IP
- Rate: 30 requests per 10 seconds (one machine sends one report a day)
- Action: Block, for 10 seconds, with the default `429` response

These values fit the Free plan, which allows one rule, a 10 second period and a 10 second
mitigation timeout, counted per IP (Cloudflare docs, "Rate limiting rules", Availability). The
rule runs before the Worker, so blocked requests cost no Worker invocation or D1 read.

## What it stores

One row per random id and per day in `reports` (see `schema.sql`): the counts of the report, its
version, operating system and architecture, and the day it was received (no time of day). A
report sent again for the same day replaces the earlier one.

`post_counts` keeps how many reports an id sent on a given day, for the rate limit, for 2 days.
The index `reports_received_day` keeps the daily capacity count cheap; on a database created
before it, apply it with the `CREATE INDEX IF NOT EXISTS reports_received_day` line of
`schema.sql`.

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
pnpm brands  # regenerate src/brands.ts from static/brands.js
pnpm check   # src/brands.ts up to date, tsc --noEmit
pnpm test    # validator and Worker tests (Node's SQLite stands in for D1), node --test
```
