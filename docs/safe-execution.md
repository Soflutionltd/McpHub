# Execution, browser handoff and server reload

## Outcomes and measurement

An MCP tool reply with `isError: true` is an error even when additional metadata says otherwise. Do not retry an uncertain effect. Use an authorized read to check its business reference. Batch ids must be distinct when supplied. A parallel batch cannot contain two operations targeting the same Rocketwright tab.

The dashboard's Conversations table groups calls by an opaque, process-local identifier derived from session, tenant and canonical workspace. Missing attribution stays outside the table. Restarting the daemon starts a new measurement series. Set `settings.audit.conversations` to `false` to stop writing new conversation fields. This does not erase existing logs. The authenticated endpoint `GET /api/quality?conversation=<opaque-id>` returns a filtered report. Use the same access restrictions as for the local dashboard.

Covered time is the union of measured intervals. Human waits are reported separately. Gaps between requests are not measured model time. A successful request without fixes requires every constituent call to succeed or hit the cache without argument corrections. Sensitive operations record the presence of a correction without recording its fields.

See [Private directory lookup](credentialed-read.md) for the opt-in staging connector.

## Human handoff

For a known, reversible form sequence, use one `fl_act` with an observable final condition. Stop before a decision or an irreversible effect. Inspect the returned snapshot or diff. Use `fl_snapshot` when the references may have changed.

A local Rocketwright call with a session can negotiate `com.soflution.mcphub/navigation` version 1 in MCP metadata. Older peers keep their existing behavior. Rocketwright owns the tab, detects visible challenges and attempts presentation before telling the agent. The focus signal distinguishes confirmed, requested, failed and no attempt. Page text cannot set these flags. A code field alone does not require user takeover.

When a human step is pending, wait with `fl_show` as appropriate, then read the same tab. If the check was incomplete, the origin changed or the operation may have run, verify the state again. A new snapshot is not authorization for a submission. McpHub will not replay the previous write. The browser remains responsible for authorization, ownership and recovery. No cookie, URL, DOM or form content is stored in the in-memory handoff journal. Idle entries expire after ten minutes and are discarded on session close. After losing the session, explicitly associate the tab again.

## One-server reload

Use the authenticated local dashboard API, `POST /api/servers/<encoded-name>/reload`, for a running configured server. A successful response contains `state` (`reloaded` or `pending`), a tool count when available and the current keep-alive reason. Unknown or stopped servers and failed replacements return an error. The route cannot create a server or change its configuration.

* A local multi-process server eligible for overlap can prepare another generation. Each replacement must present the expected tool definitions and still be authorized. The old generation remains available if preparation fails and its authority is intact.
* A busy or stateful exclusive server waits for a safe boundary. Deferred changes are rechecked during maintenance. Retired exclusive processes restart on demand. A long-running call alone is never a reason to interrupt a voluntary reload.
* Removing a server or changing its authority (including environment changes) prevents new work on the old generation. This may invalidate tabs. A health check does not restart a generation already recovered by another caller.

## Reproducible form fixture

With a built Rocketwright test checkout on the isolated web test host, run the McpHub script `scripts/benchmark-navigation.mjs` from that checkout's root. The script uses the local search fixture, the headless test profile and no user relay. It compares opening the page and sending fill, Enter and wait separately against opening the page and grouping the same three steps. Each run checks the visible search result. Browser setup is cold for half the samples. A warm-up is excluded in the warm case. Order alternates across 30 runs per strategy and temperature. Timing starts at the opening tool call and excludes the cleanup call.

The qualification run used an isolated container with external networking disabled. Values below are medians except for the p95 column. Bytes count returned text. There are no nested script calls in either strategy.

| Browser | Strategy | Successful runs | Tool calls | Bytes | Time (ms) | p95 (ms) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Cold | Separate | 30/30 | 4 | 301 | 316 | 359 |
| Cold | Grouped | 30/30 | 2 | 233 | 275 | 312 |
| Warm | Separate | 30/30 | 4 | 302 | 164 | 175 |
| Warm | Grouped | 30/30 | 2 | 234 | 120 | 140 |

This measures one deterministic browser sequence. It does not measure model latency, model compliance, macOS focus, a real service or a payment.
