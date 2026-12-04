// Receives the anonymous daily usage reports of McpHub (see PRIVACY.md in the repository).
// Stores one row per (id, day). Never reads or stores the IP address, headers or cookies.

import { MAX_BODY_BYTES, validateBody } from "./validate.ts";

export interface Env {
  DB: D1Database;
}

/** Reports accepted per id and per day of receipt; more are refused with 429. */
const MAX_POSTS_PER_DAY = 20;
/**
 * Rows received on one day, all ids together, past which new reports are refused with 429: a
 * flood of made-up ids cannot fill the database. A report replacing its own row still passes.
 */
export const MAX_REPORTS_PER_DAY = 50_000;
const PATH = "/v1/mcphub";

function reply(status: number, error?: string): Response {
  return new Response(error === undefined ? null : JSON.stringify({ error }), {
    status,
    headers: {
      ...(error === undefined ? {} : { "content-type": "application/json" }),
      "cache-control": "no-store",
      "x-content-type-options": "nosniff",
    },
  });
}

async function readBody(request: Request): Promise<string | null> {
  const declared = Number(request.headers.get("content-length") ?? "0");
  if (declared > MAX_BODY_BYTES) return null;
  if (!request.body) return "";
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > MAX_BODY_BYTES) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }
  const joined = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    joined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder().decode(joined);
}

async function handlePost(request: Request, env: Env): Promise<Response> {
  if (!(request.headers.get("content-type") ?? "").toLowerCase().startsWith("application/json")) {
    return reply(415, "content-type must be application/json");
  }
  const body = await readBody(request);
  if (body === null) return reply(413, "body too large");
  const result = validateBody(body);
  if (!result.ok) return reply(400, result.error);
  const report = result.report;

  const today = new Date().toISOString().slice(0, 10);
  const counted = await env.DB.prepare(
    "INSERT INTO post_counts (id, day, posts) VALUES (?1, ?2, 1) ON CONFLICT (id, day) DO UPDATE SET posts = posts + 1 RETURNING posts",
  )
    .bind(report.id, today)
    .first<{ posts: number }>();
  if (!counted || counted.posts > MAX_POSTS_PER_DAY) return reply(429, "too many reports today");

  const received = await env.DB.prepare(
    "SELECT COUNT(*) AS total, EXISTS (SELECT 1 FROM reports WHERE id = ?1 AND day = ?2) AS known FROM reports WHERE received_day = ?3",
  )
    .bind(report.id, report.day, today)
    .first<{ total: number; known: number }>();
  if (!received || (received.total >= MAX_REPORTS_PER_DAY && !received.known)) {
    return reply(429, "daily capacity reached");
  }

  await env.DB.prepare(
    `INSERT INTO reports (id, day, version, os, arch, enabled_servers, servers, client, clients, panics, received_day)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
     ON CONFLICT (id, day) DO UPDATE SET
       version = excluded.version, os = excluded.os, arch = excluded.arch,
       enabled_servers = excluded.enabled_servers, servers = excluded.servers,
       client = excluded.client, clients = excluded.clients, panics = excluded.panics,
       received_day = excluded.received_day`,
  )
    .bind(
      report.id,
      report.day,
      report.version,
      report.os,
      report.arch,
      report.enabledServers,
      JSON.stringify(report.servers),
      JSON.stringify(report.client),
      JSON.stringify(report.clients),
      JSON.stringify(report.panics),
      today,
    )
    .run();
  return reply(204);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname !== PATH) return reply(404, "not found");
    if (request.method !== "POST") return reply(405, "only POST");
    return handlePost(request, env);
  },

  // Daily: reports older than 13 months, and rate-limit counters older than 2 days, are deleted.
  async scheduled(_controller: ScheduledController, env: Env): Promise<void> {
    await env.DB.batch([
      env.DB.prepare("DELETE FROM reports WHERE day < date('now', '-13 months')"),
      env.DB.prepare("DELETE FROM post_counts WHERE day < date('now', '-2 days')"),
    ]);
  },
} satisfies ExportedHandler<Env>;
