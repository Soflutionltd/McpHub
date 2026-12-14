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
