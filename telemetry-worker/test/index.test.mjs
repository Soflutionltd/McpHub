// Worker entry point against the real schema, on Node's built-in SQLite standing in for D1.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import worker, { MAX_REPORTS_PER_DAY } from "../src/index.ts";

const SCHEMA = readFileSync(new URL("../schema.sql", import.meta.url), "utf8");

/** The part of the D1 binding the Worker uses: prepare, bind, first, run. */
function fakeD1() {
  const db = new DatabaseSync(":memory:");
  db.exec(SCHEMA);
  const prepare = (sql) => {
    let values = [];
    const statement = {
      bind: (...bound) => {
        values = bound;
        return statement;
      },
      first: async () => db.prepare(sql).get(...values) ?? null,
      run: async () => db.prepare(sql).run(...values),
    };
    return statement;
  };
  return { db, DB: { prepare } };
}

const yesterday = () => new Date(Date.now() - 86_400_000).toISOString().slice(0, 10);
const today = () => new Date().toISOString().slice(0, 10);

function report(id) {
  return {
    schema: 1,
    id,
    day: yesterday(),
    version: "5.20.0",
    os: "macos",
    arch: "aarch64",
    enabledServers: 3,
    servers: { github: { calls: 1, errors: 0, cached: 0, denied: 0, avgMs: 10 } },
    client: { calls: 1, bootstrapCalls: 0 },
  };
}

const post = (env, body) =>
  worker.fetch(
    new Request("https://telemetry.example/v1/mcphub", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    }),
    env,
  );

const hexId = (n) => n.toString(16).padStart(64, "0");

test("a report is stored, an unknown brand is refused before touching the database", async () => {
  const env = fakeD1();
  assert.equal((await post(env, report(hexId(1)))).status, 204);
  const unknown = { ...report(hexId(2)), servers: { "acme-internal": report(hexId(2)).servers.github } };
  const refused = await post(env, unknown);
  assert.equal(refused.status, 400);
  assert.match((await refused.json()).error, /not a public brand/);
  assert.equal(env.db.prepare("SELECT COUNT(*) AS n FROM reports").get().n, 1);
  assert.equal(env.db.prepare("SELECT COUNT(*) AS n FROM post_counts").get().n, 1);
});

test("past the global daily cap, new ids are refused and known rows are still replaced", async () => {
  const env = fakeD1();
  const insert = env.db.prepare(
    "INSERT INTO reports (id, day, version, os, arch, enabled_servers, servers, client, clients, panics, received_day) VALUES (?, ?, '5.20.0', 'macos', 'aarch64', 0, '{}', '{}', '[]', '[]', ?)",
  );
  env.db.exec("BEGIN");
  for (let n = 0; n < MAX_REPORTS_PER_DAY; n++) insert.run(hexId(n), yesterday(), today());
  env.db.exec("COMMIT");

  const refused = await post(env, report(hexId(MAX_REPORTS_PER_DAY + 1)));
  assert.equal(refused.status, 429);
  assert.equal((await refused.json()).error, "daily capacity reached");
  assert.equal(env.db.prepare("SELECT COUNT(*) AS n FROM reports").get().n, MAX_REPORTS_PER_DAY);

  // A machine already counted today sends its report again: the row is replaced, not added.
  assert.equal((await post(env, report(hexId(7)))).status, 204);
  const row = env.db.prepare("SELECT enabled_servers FROM reports WHERE id = ?").get(hexId(7));
  assert.equal(row.enabled_servers, 3);
  assert.equal(env.db.prepare("SELECT COUNT(*) AS n FROM reports").get().n, MAX_REPORTS_PER_DAY);

  // Rows received on another day do not count towards today's cap.
  env.db.prepare("UPDATE reports SET received_day = '2000-01-01'").run();
  assert.equal((await post(env, report(hexId(MAX_REPORTS_PER_DAY + 1)))).status, 204);
});

test("the per-id limit still answers 429 after 20 reports", async () => {
  const env = fakeD1();
  for (let n = 0; n < 20; n++) assert.equal((await post(env, report(hexId(1)))).status, 204);
  const refused = await post(env, report(hexId(1)));
  assert.equal(refused.status, 429);
  assert.equal((await refused.json()).error, "too many reports today");
});
