# Offline engine benchmark

Use Python 3.9+ (standard library only), Linux or macOS, and two **trusted local**
McpHub executables built with the same profile. Run from the repository root:

```sh
python3 -B scripts/engine-bench.py run ../reference-moteur/target/debug/McpHub -o target/engine-baseline.json
python3 -B scripts/engine-bench.py run target/debug/McpHub -o target/engine-candidate.json
python3 -B scripts/engine-bench.py compare target/engine-baseline.json target/engine-candidate.json
```

Each session starts in a fresh temporary directory with a clean environment,
private home, empty file vault, projects and agents paths, and only the script's
Python stdio fixture configured. No credentials, shared daemon or real servers
are needed. The native client gets a non-HTTP daemon URL and a reserved,
non-listening loopback port so it uses the local stdio path.

## Reading a report

The same 128-tool fixture runs directly (`direct`), through `McpHub stdio`
(`stdio`), and through `McpHub client` (`client`). Defaults:

* `initialize`, `list` and `catalog`: elapsed time from process launch through
  initialization, tool listing, then a searchable index (direct: listing only).
  One cold process per agent, not a cold OS disk cache. Index probes are spaced
  by 10 ms. With four agents the startup p95 is the slowest launch.
* `warm`: 100 sequential echo calls after 10 warmups, including pipe I/O and JSON.
  `overhead` subtracts the matching direct percentile, not individual samples.
* `large`: 20 complete 256 KiB text responses, using `raw` on the native client.
  The content guard separately exercises its default clipping and continuation note.
* `parallel`: four independent stdio sessions start their timed loops together,
  100 calls each. Latencies are pooled; throughput uses wall time. This measures
  multiple local agents, not contention inside a shared HTTP daemon.
* `cpu_ms`: sum of user and system time from `wait4` over the sessions' full lives.
  `peak_rss_kib`: largest single session high-water mark, not summed memory.
  OS accounting can include reaped descendants. The Python driver is excluded.

Percentiles use nearest ranks. Keep `--samples` and `--agents` identical between
runs. Compare repeated runs on the same idle machine; CI never gates on speed.
Linux and macOS CI build the first parent (the base of a pull request merge,
or the preceding commit on a push) and candidate in separate target directories.
Both binaries run the candidate's fixture on the same runner. The comparison
prints deltas, and both reports are saved as workflow artifacts.

## Content guard

Reports include UTF-8 byte counts and SHA-256 per deterministic model-facing
message: initialization instructions, tool definitions, compact and expanded
searches, Unicode echo, large result and native raw result where applicable.
Serialization is compact JSON preserving key order and exact strings; missing
instructions contribute zero bytes. Transport IDs, versions, readiness polling
and timing samples are excluded. Equal messages imply equal tokenization for
the same tokenizer and framing on these scenarios, not a universal token count.

`compare` rejects differing workloads or changed messages, including same-length
edits. CI runs `run --check-content` against the pre-refactor fingerprints and
uploads the JSON even on a fingerprint mismatch. Review any intentional protocol
change before updating `REFERENCE` in the script.
