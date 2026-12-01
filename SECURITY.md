# Security policy

## Reporting a vulnerability

Report it privately with GitHub's **[Report a vulnerability](https://github.com/Soflutionltd/McpHub/security/advisories/new)** form (Security tab of this repository). Please do not open a public issue for a vulnerability.

Say what you found, how to reproduce it, and which version and system you used (`McpHub version`). The maintainer answers on the report itself, fixes confirmed vulnerabilities in a new release, and credits you in its notes unless you prefer otherwise.

## Supported versions

Only the latest release is supported. McpHub updates itself from signed releases unless `"autoUpdate": false` is set, so most installations run it.

## What McpHub protects against, and what it does not

McpHub stands between an AI agent and the MCP servers it uses. It is built to limit what a server, a tool description or a web page can do through an agent: servers run in a sandbox (macOS and Linux), a tool whose definition changes is quarantined, secrets stay in the system keychain, an agent cannot supply a secret or approve its own confirmation, and every call is recorded.

It does not protect against:

- a program already running with your user account, which can read what you can read;
- an agent you gave a terminal to: it can do what you can do in that terminal;
- a server you chose to run outside the sandbox, or on Windows, where there is no sandbox;
- flaws in the MCP servers themselves.

The sandbox is the system's own (`sandbox-exec` on macOS, bubblewrap on Linux), not a full container. The details are in the [Security section of the README](README.md#%EF%B8%8F-security).

## State of review

McpHub has one maintainer and has not been audited by an independent party. The claims above can be checked in the source code, which is public under the MIT license, and reports from outside are welcome.

## Verifying a release

Every release carries a SHA-256 checksum next to each archive (`shasum -a 256 -c <archive>.sha256`) and a manifest (`latest.json`) signed with minisign; the public key is compiled into McpHub and can be read in `src/update.rs`. The macOS binaries are signed with a Developer ID and notarized by Apple: `codesign -dv --verbose=2 ~/.local/bin/McpHub` shows who signed the one you installed.
