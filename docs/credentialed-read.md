# Private directory lookup

Disabled by default. This is a local, read-only qualification pilot. It never submits invoices. Do not copy real credentials, company numbers or vault references into this repository.

## Provisioning

An owner must create a regular, user-owned file named `credentialed-read.json` in the hub's private configuration directory, outside the project. Use mode 0600. Use these fields. Choose exactly one executable policy.

* `project` is the canonical absolute path of the authorized workspace.
* `environment` must be `staging`.
* `account_id`, `vault_id` and `item_id` identify the verified LocalVault owner, vault and dedicated API item. The primary account uses `primary`. The item must have exactly the staging API origin, with no OTP or custom fields.
* `executable_sha256` pins the trusted local vault executable. Verify the new executable separately before rotating this pin.
* Alternatively, on macOS only, omit `executable_sha256` and set `macos_signed_localvault` to the boolean `true`. Only an owner-controlled regular file signed by Apple-trusted Soflution team TB8CC687M3 with identifier `vault-mcp` is accepted. Each request compares the executable file digest recorded when the connector pool started with the current file digest, and checks the file again after the read. This does not attest the running process memory. Reload the LocalVault server after upgrading its binary if an older process is still running. Neither policy grants access to additional vaults, items, hosts or operations.
* `issuer_fixture` and `recipient_fixture` are distinct authorized test identifiers. Preserve all leading zeros. Nine digits use 0002 and fourteen use 0009.

The binding grants no permissions. The local project policy, client profile, tool approvals and LocalVault access must independently permit the read. A locked vault or mismatched identity stops the operation. Interactive vault confirmation challenges are refused without forwarding a private item-specific token or prompt to the caller. This pilot requires an independently permitted direct read. Remove the binding to disable future reads. Allow up to 15 seconds for an in-flight lookup to finish after DNS resolution.

## Client contract

Call `mcphub_call` in the authorized workspace with the following fields.

```json
{"server":"mcphub","tool":"credentialed_read","arguments":{"operation":"b2brouter.fr.directory.lookup","environment":"staging","targets":["issuer_fixture","recipient_fixture"]}}
```

Only the pinned local transport can provide the item. The daemon checks the account, vault, item and origin before using the credential in memory. Requests are restricted to HTTPS GET on the staging directory and never follow redirects. No client-supplied headers, URLs or vault references are accepted. Scripts, remote clients and tenants are excluded.

Each row contains the alias, status, time and optional retry delay. A 202 may yield `pending` after the bounded polling window. Only `found` confirms a matching directory identity. Neither a directory match nor an HTTP 200 confirms platform designation or delivery. Treat `unverified`, `denied` and transport errors as unresolved. Never fall back to a production credential.
