// Strict validation of an McpHub usage report, schema version 1.
// Anything not described here is refused: unknown keys, out-of-range numbers, unknown enum
// values, oversized bodies. Mirrors src/telemetry.rs in the McpHub repository.

import { BRANDS } from "./brands.ts";

export const MAX_BODY_BYTES = 32 * 1024;
export const MAX_COUNT = 1_000_000_000;
const MAX_SERVERS = 200;
const MAX_PANICS = 20;
const MAX_LINE = 10_000_000;

export const OS_VALUES = ["macos", "linux", "windows", "other"] as const;
export const ARCH_VALUES = ["x86_64", "aarch64", "other"] as const;
export const CLIENT_APPS = [
  "claude-code",
  "claude-desktop",
  "cursor",
  "codex",
  "windsurf",
  "vscode",
  "zed",
  "other",
] as const;

export interface ServerBucket {
  calls: number;
  errors: number;
  cached: number;
  denied: number;
  avgMs: number;
}

export interface PanicEntry {
  file: string;
  line: number;
  count: number;
}

export interface Report {
  schema: 1;
  id: string;
  day: string;
  version: string;
  os: (typeof OS_VALUES)[number];
  arch: (typeof ARCH_VALUES)[number];
  enabledServers: number;
  servers: Record<string, ServerBucket>;
  client: { calls: number; bootstrapCalls: number };
  clients: (typeof CLIENT_APPS)[number][];
  panics: PanicEntry[];
}

export type Validation = { ok: true; report: Report } | { ok: false; error: string };

const ID = /^[0-9a-f]{64}$/;
const DAY = /^\d{4}-\d{2}-\d{2}$/;
const VERSION = /^\d{1,4}\.\d{1,4}\.\d{1,4}(?:[-+][0-9A-Za-z.-]{1,32})?$/;
const BUCKET = /^[a-z0-9][a-z0-9._-]{0,63}$/;
const FILE = /^[A-Za-z0-9._/+-]{1,160}$/;

const TOP_REQUIRED = [
  "schema",
  "id",
  "day",
  "version",
  "os",
  "arch",
  "enabledServers",
  "servers",
  "client",
];
const TOP_OPTIONAL = ["clients", "panics"];
const BUCKET_KEYS = ["calls", "errors", "cached", "denied", "avgMs"];
const CLIENT_KEYS = ["calls", "bootstrapCalls"];
const PANIC_KEYS = ["file", "line", "count"];

class Invalid extends Error {}

function fail(message: string): never {
  throw new Invalid(message);
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function exactKeys(value: unknown, required: string[], optional: string[], where: string): Record<string, unknown> {
  if (!isObject(value)) fail(`${where} must be an object`);
  for (const key of Object.keys(value)) {
    if (!required.includes(key) && !optional.includes(key)) fail(`${where}.${key} is not allowed`);
  }
  for (const key of required) {
    if (!(key in value)) fail(`${where}.${key} is missing`);
  }
  return value;
}

function integer(value: unknown, min: number, max: number, where: string): number {
  if (typeof value !== "number" || !Number.isInteger(value) || value < min || value > max) {
    fail(`${where} must be a whole number between ${min} and ${max}`);
  }
  return value;
}

function oneOf<T extends string>(value: unknown, allowed: readonly T[], where: string): T {
  if (typeof value !== "string" || !(allowed as readonly string[]).includes(value)) {
    fail(`${where} must be one of ${allowed.join(", ")}`);
  }
  return value as T;
}

function matching(value: unknown, pattern: RegExp, where: string): string {
  if (typeof value !== "string" || !pattern.test(value)) fail(`${where} is malformed`);
  return value;
}

/** A real calendar day, from about 400 days ago to tomorrow (clock skew). */
function validDay(value: unknown, now: Date): string {
  const day = matching(value, DAY, "day");
  const parsed = new Date(`${day}T00:00:00Z`);
  if (Number.isNaN(parsed.getTime()) || parsed.toISOString().slice(0, 10) !== day) fail("day is not a calendar day");
  const ageDays = (now.getTime() - parsed.getTime()) / 86_400_000;
  if (ageDays > 400 || ageDays < -1) fail("day is out of range");
  return day;
}

function validate(payload: unknown, now: Date): Report {
  const top = exactKeys(payload, TOP_REQUIRED, TOP_OPTIONAL, "report");
  if (top.schema !== 1) fail("schema must be 1");

  if (!isObject(top.servers)) fail("servers must be an object");
  const names = Object.keys(top.servers);
  if (names.length > MAX_SERVERS) fail(`servers has more than ${MAX_SERVERS} entries`);
  const servers: Record<string, ServerBucket> = {};
  for (const name of names) {
    matching(name, BUCKET, "servers key");
    // Only public brand names leave a machine; every other server is counted under "other".
    if (name !== "other" && !BRANDS.has(name)) fail(`servers key ${name} is not a public brand`);
    const bucket = exactKeys(top.servers[name], BUCKET_KEYS, [], `servers.${name}`);
    servers[name] = {
      calls: integer(bucket.calls, 0, MAX_COUNT, `servers.${name}.calls`),
      errors: integer(bucket.errors, 0, MAX_COUNT, `servers.${name}.errors`),
      cached: integer(bucket.cached, 0, MAX_COUNT, `servers.${name}.cached`),
      denied: integer(bucket.denied, 0, MAX_COUNT, `servers.${name}.denied`),
      avgMs: integer(bucket.avgMs, 0, MAX_COUNT, `servers.${name}.avgMs`),
    };
  }

  const client = exactKeys(top.client, CLIENT_KEYS, [], "client");

  const clients: (typeof CLIENT_APPS)[number][] = [];
  if (top.clients !== undefined) {
    if (!Array.isArray(top.clients) || top.clients.length > CLIENT_APPS.length) fail("clients must be a short list");
    for (const app of top.clients) {
      const known = oneOf(app, CLIENT_APPS, "clients[]");
      if (clients.includes(known)) fail("clients has duplicates");
      clients.push(known);
    }
  }

  const panics: PanicEntry[] = [];
  if (top.panics !== undefined) {
    if (!Array.isArray(top.panics) || top.panics.length > MAX_PANICS) fail(`panics must be a list of at most ${MAX_PANICS}`);
    for (const entry of top.panics) {
      const panic = exactKeys(entry, PANIC_KEYS, [], "panics[]");
      const file = matching(panic.file, FILE, "panics[].file");
      if (file.startsWith("/") || file.split("/").some((part) => part === "" || part === "..")) fail("panics[].file is malformed");
      panics.push({
        file,
        line: integer(panic.line, 0, MAX_LINE, "panics[].line"),
        count: integer(panic.count, 1, MAX_COUNT, "panics[].count"),
      });
    }
  }

  return {
    schema: 1,
    id: matching(top.id, ID, "id"),
    day: validDay(top.day, now),
    version: matching(top.version, VERSION, "version"),
    os: oneOf(top.os, OS_VALUES, "os"),
    arch: oneOf(top.arch, ARCH_VALUES, "arch"),
    enabledServers: integer(top.enabledServers, 0, MAX_COUNT, "enabledServers"),
    servers,
    client: {
      calls: integer(client.calls, 0, MAX_COUNT, "client.calls"),
      bootstrapCalls: integer(client.bootstrapCalls, 0, MAX_COUNT, "client.bootstrapCalls"),
    },
    clients,
    panics,
  };
}

/** Validates a raw request body: size first, then JSON, then every field. */
export function validateBody(body: string, now: Date = new Date()): Validation {
  if (new TextEncoder().encode(body).length > MAX_BODY_BYTES) return { ok: false, error: "body too large" };
  let payload: unknown;
  try {
    payload = JSON.parse(body);
  } catch {
    return { ok: false, error: "body is not JSON" };
  }
  try {
    return { ok: true, report: validate(payload, now) };
  } catch (error) {
    if (error instanceof Invalid) return { ok: false, error: error.message };
    throw error;
  }
}
