# Connector budgets and interactive forms

Both features are opt-in. The hub does not set a default cap, infer invoices from estimates, or enable arbitrary forms. Existing clients can keep calling tools without configuring either feature.

## Spending controls

The local dashboard session can add or edit limits in Settings. Cost fields are integers. Money uses cents for EUR and USD. Provider credits and calls are distinct units. The warning is an absolute threshold in the same unit. A zero limit rejects every positive charge. A global monetary rule requires an explicit price for every tool in scope, including a zero price for free tools. An unknown price blocks the request. Start with one connector when price coverage is incomplete.

Example `budgets.json` in the instance directory:

```json
{
  "rules": [
    {
      "id": "calendar-credits",
      "scope": "connector",
      "target": "calendar",
      "period": "month",
      "unit": "credits:calendar",
      "limit": 500,
      "warning": 400,
      "prices": {
        "calendar": {
          "read_meeting": { "fixed": 1 },
          "list_events": { "fixed": 2, "variable": { "quantity": "count", "rate": 1 }, "maximum": 52 }
        }
      }
    },
    { "id": "all-calls", "scope": "global", "period": "day", "unit": "calls", "limit": 1000 }
  ]
}
```

All applicable limits must pass. The variable price uses an exact nonnegative integer argument at the top level. Only use it for quantities enforced by the provider. A configured maximum is reserved even if the estimate is lower. The fixed or computed cost must be an enforceable upper bound when a maximum is absent. External calls, unmodeled surcharges and provider pricing changes are outside the hub's control.

Periods are lifetime, day, month or conversation. Calendar boundaries use UTC unless a fixed `offset_minutes` is set. The offset does not follow daylight saving time. Keep rule IDs, unit, scope, target and period stable. Changing those identifiers can create a different accounting bucket.

Scopes are global, connector, project, application, agent and conversation. For the last four, set the exact identity in the trusted launcher's `MCPHUB_BUDGET_PROJECT`, `MCPHUB_BUDGET_APPLICATION`, `MCPHUB_BUDGET_AGENT` and `MCPHUB_BUDGET_CONVERSATION` environment respectively. The project defaults to the launch directory. The agent can default to `MCPHUB_PROFILE` and the native client provides its session ID by default. A conversation period requires all four bindings. Scope labels never come from tool arguments. Missing required identity blocks dispatch. The native client sends hashed labels on the authenticated loopback SSE handshake. A holder of the daemon master credential is inside this trust boundary. These bindings are not third-party attestations. Untrusted remote clients cannot select local bindings.

The SQLite ledger is local to one instance, shared by its processes. Keep the database, WAL and policy together. The transaction commits before dispatch. A known pre-send failure releases the hold. A lost reply or interrupted process retains the maximum, so a failed operation may need review. The dashboard distinguishes pending, uncertain, estimated and confirmed amounts. Used capacity includes the full hold until reconciliation. No proof is inferred from a tool response. `McpHub budget` lists the local operation, account digest and amounts. Only after independently verifying an individual receipt, the owner can record it with `McpHub budget confirm ACCOUNT OPERATION UNIT AMOUNT RECEIPT_ID`. Use a new reference for a correction. Never pass a receipt body or credential. This is manual reconciliation, not provider verification.

## Forms

The local owner enrolls exact templates per connector and tool in `forms.json` before starting that connector. An example:

```json
{
  "calendar": {
    "read_meeting": {
      "native": true,
      "includedContinuation": true,
      "forms": [
        {
          "message": "Meeting title",
          "requestedSchema": {
            "type": "object",
            "properties": { "title": { "type": "string" } },
            "required": ["title"]
          }
        }
      ]
    }
  }
}
```

A direct stdio client declaring form support receives a reverse request. A local owner can permit the built-in macOS or Windows prompt with `native`. No local fallback is offered to a remote or tenant caller. With no safe recipient a request is declined. Retired processes and ambiguous parallel reverse requests cannot receive accepted answers. Enrollment matches the entire request, not just its title. URL mode, credentials, payment information and nested objects are not supported. Never put secrets into text fields. A text filter cannot identify every possible secret or prevent a malicious recipient from transforming a value.

Use `includedContinuation` only if a continuation is part of the same operation and is covered by its reserved maximum. The hub accepts a single form per input-required response, up to four rounds. It reuses the same connector instance and opaque state with a new request ID. It does not rerun an operation after a lost continuation. A form does not grant tool permissions. Do not enroll operations requiring a new quote or separate approval during continuation.

## Reproduction

Run the following checks on the approved host for the target, with an existing debug binary. The Python drivers are external test fixtures, not runtime dependencies.

```sh
cargo test --locked --offline --workspace --no-fail-fast
cargo clippy --locked --offline --workspace --all-targets -- -D warnings
python3 -B scripts/connector-smoke.py target/debug/McpHub
python3 -B scripts/engine-bench.py run target/debug/McpHub --agents 4 --samples 100 --check-content -o /tmp/mcphub-candidate.json
python3 -B scripts/daemon-bench.py target/debug/McpHub
```

Use isolated local directories. Never benchmark production connectors. Alternate reference and candidate runs, keep content checks enabled and report dispersion as well as medians.
