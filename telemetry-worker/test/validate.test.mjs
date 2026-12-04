// Validator of the telemetry Worker: node --test test/ (Node 23.6+ strips the TypeScript types).
import { test } from "node:test";
import assert from "node:assert/strict";
import { MAX_BODY_BYTES, validateBody } from "../src/validate.ts";
import { BRANDS } from "../src/brands.ts";

const NOW = new Date("2026-12-04T12:00:00Z");

function report(overrides = {}) {
  return {
    schema: 1,
    id: "a".repeat(64),
    day: "2026-12-03",
    version: "5.20.0",
    os: "macos",
    arch: "aarch64",
    enabledServers: 12,
    servers: {
      github: { calls: 10, errors: 1, cached: 2, denied: 0, avgMs: 340 },
      other: { calls: 4, errors: 0, cached: 0, denied: 1, avgMs: 90 },
    },
    client: { calls: 14, bootstrapCalls: 3 },
    clients: ["claude-code", "cursor"],
    panics: [{ file: "src/proxy.rs", line: 120, count: 1 }],
    ...overrides,
  };
}

const check = (value) => validateBody(JSON.stringify(value), NOW);

test("a well-formed report is accepted, optional lists may be absent", () => {
  const result = check(report());
  assert.equal(result.ok, true);
  assert.equal(result.report.servers.github.avgMs, 340);
  const { clients, panics, ...minimal } = report();
  assert.ok(clients && panics);
  const bare = check(minimal);
  assert.equal(bare.ok, true);
  assert.deepEqual(bare.report.clients, []);
  assert.deepEqual(bare.report.panics, []);
});

test("unknown keys are refused at every level", () => {
  for (const altered of [
    report({ hostname: "box" }),
    report({ servers: { github: { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0, args: "x" } } }),
    report({ client: { calls: 1, bootstrapCalls: 0, prompt: "x" } }),
    report({ panics: [{ file: "src/a.rs", line: 1, count: 1, message: "boom" }] }),
  ]) {
    assert.equal(check(altered).ok, false, JSON.stringify(altered));
  }
});

test("missing keys, wrong schema and malformed values are refused", () => {
  const { id, ...noId } = report();
  assert.ok(id);
  for (const altered of [
    noId,
    report({ schema: 2 }),
    report({ id: "A".repeat(64) }),
    report({ id: "a".repeat(63) }),
    report({ version: "five" }),
    report({ day: "2026-02-30" }),
    report({ day: "2024-01-01" }),
    report({ day: "2026-12-09" }),
    report({ servers: { "My CRM": { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0 } } }),
    report({ servers: { __proto__x: { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0 } } }),
    report({ servers: [] }),
  ]) {
    assert.equal(check(altered).ok, false, JSON.stringify(altered));
  }
});

test("numbers must be whole and within range", () => {
  for (const value of [-1, 1.5, 1_000_000_001, "3", null]) {
    assert.equal(check(report({ enabledServers: value })).ok, false, String(value));
    assert.equal(
      check(report({ servers: { github: { calls: value, errors: 0, cached: 0, denied: 0, avgMs: 0 } } })).ok,
      false,
      String(value),
    );
  }
  assert.equal(check(report({ panics: [{ file: "src/a.rs", line: 1, count: 0 }] })).ok, false);
});

test("enumerations are closed", () => {
  assert.equal(check(report({ os: "freebsd" })).ok, false);
  assert.equal(check(report({ arch: "riscv64" })).ok, false);
  assert.equal(check(report({ clients: ["my-agent"] })).ok, false);
  assert.equal(check(report({ clients: ["cursor", "cursor"] })).ok, false);
});

test("panic locations cannot carry a path from the machine", () => {
  for (const file of ["/Users/alice/x.rs", "../etc/passwd", "src//a.rs", "C:\\x.rs", "a b.rs"]) {
    assert.equal(check(report({ panics: [{ file, line: 1, count: 1 }] })).ok, false, file);
  }
  const tooMany = Array.from({ length: 21 }, (_, i) => ({ file: "src/a.rs", line: i, count: 1 }));
  assert.equal(check(report({ panics: tooMany })).ok, false);
});

test("bodies over 32 KB and non-JSON bodies are refused", () => {
  assert.deepEqual(validateBody("x".repeat(MAX_BODY_BYTES + 1), NOW), { ok: false, error: "body too large" });
  assert.deepEqual(validateBody("{not json", NOW), { ok: false, error: "body is not JSON" });
  const servers = Object.fromEntries(
    Array.from({ length: 201 }, (_, i) => [`s${i}`, { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0 }]),
  );
  assert.equal(check(report({ servers })).ok, false);
});

test("server keys must be a public brand from static/brands.js or other", () => {
  const counts = { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0 };
  assert.equal(check(report({ servers: { supabase: counts, stripe: counts, other: counts } })).ok, true);
  for (const name of ["acme-internal", "my-client-crm", "githubx"]) {
    const result = check(report({ servers: { [name]: counts } }));
    assert.equal(result.ok, false, name);
    assert.match(result.error, /not a public brand/);
  }
});

test("every generated brand is a valid server key", () => {
  const counts = { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 0 };
  for (const name of BRANDS) {
    assert.equal(check(report({ servers: { [name]: counts } })).ok, true, name);
  }
});
