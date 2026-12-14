# Context regression checks

Run from the repository root. Compare optimized binaries built with the same toolchain, profile and flags. Run them on the same host without concurrent compilation. Neither binary needs installation.

```sh
python3 scripts/context-bench.py /path/to/offline-fixture /path/to/before /path/to/after
python3 scripts/context-bench.py --wired /path/to/offline-fixture /path/to/before /path/to/after
```

Use a private fixture outside the checkout. Supply a sanitized `schema-cache.json` with tool schemas only, no error strings, the cache version matching the binaries, and hashes for the inert entries. Supply `config.json` with only `servers` and `settings.preload` set to `none`. Every server entry must be exactly `{"command":"/usr/bin/false"}`. Include only trusted offline test files in `agents/{skills,vendor,plugins,rules}`. Never copy credentials, real launch arguments or the production configuration. The benchmark sends protocol initialization, searches and a raw listing. It never calls a search result.

Add `--startup-only` for 40 pairs with no searches or listings.

For a noisy host, use `--paired`. Keep both binaries open and alternate which binary handles each query first. Two warm-up rounds precede 40 measured rounds (320 searches and 80 listings per version). CPU milliseconds cover the whole process including initialization, warm-up and shutdown. Memory and CPU in this mode are single observations.

Seven alternating pairs of fresh processes run in separate temporary homes. Each process warms up once before ten iterations. Timings are end-to-end stdio RPC milliseconds, including transport and client response decoding. Startup starts immediately before process creation. Memory is the process peak in KiB from wait4. Timing rows report sample count, median and nearest-rank p95. Startup and peak have only seven samples per binary. Treat their p95 as a maximum.

Rows 0–7 follow the query order in the script. Row 3 expands the first search. Row 8 is the complete list. Each row prints UTF-8 bytes of the inner MCP text, result count and a digest prefix. The comparison uses full SHA-256, including order and all fields for searches, and ordered name/origin pairs for the listing. A changed response fails the run. Equal responses establish equivalence for this sample, not the correctness of every possible recommendation.

The wired variant models a local catalog with 16 missing links. Its search context names Codex. It separately probes initialization messages for Cursor, Claude Code and Codex without starting those applications. This measures the server's reply, not how much an editor actually reads. Client-side tokenization and execution of hooks are outside this test.

## Dashboard

With Playwright and Chrome available, run the intercepted, synthetic UI checks in each language. The optional PW variable points to the installed Playwright module. Set MCPHUB_SHOTS to a private directory to save screenshots.

```sh
MCPHUB_TEST_LOCALE=fr-FR node scripts/test-dashboard-context.cjs
MCPHUB_TEST_LOCALE=en-US node scripts/test-dashboard-context.cjs
```

The HTTP integration test `stale_category_edit_is_rejected_and_sync_preserves_assignments` uses the real local test daemon in a temporary home. It verifies stale revision rejection, sync and transfer separately from UI fixtures.

## Context signals and search monitoring

Run `python3 scripts/test-context-receipts.py target/release/McpHub` with a local build. It starts the native client in temporary homes with an inert status endpoint, simulates three client identities and verifies the daily counters. No editor or real project is used.

A host may include these optional request metadata fields on tools/call:

```json
{
  "_meta": {
    "io.modelcontextprotocol/clientInfo": {"name": "cursor", "version": "1"},
    "com.soflution.mcphub/conversationId": "current-thread",
    "com.soflution.mcphub/contextReceipt": {
      "rules": true,
      "guards": true,
      "skills": true,
      "skillNoticeSha256": "<lowercase SHA-256 of exact UTF-8 bootstrap skills string>"
    }
  }
}
```

Only send true flags on receipt. Repeating flags increments the counters again. These signals are untrusted and cannot change access, policy or memory recall. The digest can omit only the identical bootstrap skills notice on the current request. For Claude Code, the client can also omit the same notice already included at initialization. MemoryPilot still requires its separate fresh, conversation-specific injection trace. Explicit reads are always available subject to normal permissions.

Measures groups daily counts by recognized client family, grouping unknown names under other. Native skills/get and successful mcphub/skill_read responses count as skills served. Instructions count initialization responses. A missing signal is unknown. The additional counters contain no conversation IDs, rule contents, prompts or project names.

Indexed searches use a process-local history of up to 128 outstanding result pages and 256 outcomes. The first eligible execution within 90 seconds can contribute one outcome for a listed tool. The tie breaker applies to equal scores only, excluding groups containing the exact requested name. It expires after 30 minutes. Scope includes local session, client, absolute working directory, tenant, profile, optional host thread, query, server filter and response mode. Without a thread ID, isolation ends at the client session. Without a session or absolute directory it stays off. Existing aggregate popularity remains separate.

The dashboard compares two consecutive rolling windows of 32 first-page indexed searches per mode since service startup, independently of the selected date range. An alert requires a median increase above 1.5 times the previous value plus 1 ms, average estimated response tokens above 1.25 times the previous average plus 100, or at least five additional empty searches. Token estimates use UTF-8 bytes divided by four, rounded up. Empty results are an indirect signal and cannot measure whether a user liked a recommendation.

## Shared dashboard categories

Use `mcphub_search` with these queries from a local owner session.

- `category:*` returns the ordered dashboard IDs and labels on demand.
- `category:design` browses the matching indexed tools and readable skills. The first page includes visible server names. Use `offset` and `top_k` to page through results.
- `category:design animation` searches within the category. Set `server` to an MCP server for its tools or to `mcphub` for skills alone.
- `mcphub_call` also accepts `server=mcphub`, `tool=skills_list`, `arguments={"category":"design"}`.

Use IDs for renamed categories and names containing spaces. Manual assignments take priority over front matter, then automatic suggestions. A transfer redirects old automatic assignments. Dashboard-only external skills, sleeping servers and tools hidden by project permissions remain subject to normal visibility rules. An unknown ID fails closed. Remote and tenant sessions do not expose the owner's private taxonomy.

Normal responses carry no group list or per-result category field. When the index is warm, a built-in category word can break a tie between equally ranked tools after usage feedback. It cannot remove a candidate. Explicit category searches use the current dashboard assignments. Project restrictions apply before pagination and the client filters the response again.

Run `python3 scripts/context-bench.py --categories FIXTURE BEFORE AFTER` with the same sanitized, default-category fixture. This checks descriptor size on both transports, times ordinary category words and compares paginated skill results with filtered listings. Run the existing paired tests separately for full-response equivalence on ordinary searches.
