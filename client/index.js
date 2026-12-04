#!/usr/bin/env node

import { randomUUID } from 'node:crypto';
import { open, readFile, rename, stat, unlink, writeFile } from 'node:fs/promises';
import { existsSync, readdirSync, realpathSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, isAbsolute, join, normalize, parse, sep } from 'node:path';

import { Client, ProtocolError, SdkError, SdkErrorCode, SSEClientTransport } from '@modelcontextprotocol/client';
import { getDefaultEnvironment, StdioClientTransport } from '@modelcontextprotocol/client/stdio';
import { CLIENT_INFO_META_KEY, McpServer } from '@modelcontextprotocol/server';
import { serveStdio, StdioServerTransport } from '@modelcontextprotocol/server/stdio';
import { encode as encodeToon } from '@toon-format/toon';
import { z } from 'zod';
import {
  announceRoutingInTools,
  buildRoutingTable,
  routingServers,
  routingTextLimit,
  routingToolName
} from './routing.js';
import {
  announceSkillsInTools,
  holdCatalogRequests,
  resolveAgentsDirectory,
  serveAgentSkills,
  skillsNotice
} from './skills.js';
import { resultTokens } from './tokens.js';

// Instance nommée (un McpHub par client) : mêmes règles que le moteur Rust.
const instanceName = process.env.MCPHUB_INSTANCE || undefined;
if (
  instanceName &&
  (!/^[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?$/.test(instanceName) || instanceName.startsWith('tenant'))
) {
  throw new Error(
    `MCPHUB_INSTANCE="${instanceName}" is invalid: use 1 to 32 lowercase letters, digits or dashes, not starting with "tenant".`
  );
}
if (instanceName && !process.env.MCPHUB_PORT) {
  throw new Error('MCPHUB_PORT is required with MCPHUB_INSTANCE (each instance has its own port).');
}
const instanceEnv = Object.fromEntries(
  ['MCPHUB_INSTANCE', 'MCPHUB_PORT', 'MCPHUB_HOME', 'MCPHUB_VAULT_SERVICE']
    .filter((key) => process.env[key])
    .map((key) => [key, process.env[key]])
);

const hubDirectory =
  process.env.MCPHUB_HOME ||
  join(homedir(), instanceName ? `.McpHub-${instanceName}` : '.McpHub');
const projectsPath = process.env.MCPHUB_PROJECTS ?? join(hubDirectory, 'projects.json');
const tenantsDirectory = join(hubDirectory, 'tenants');
const usagePath = join(hubDirectory, 'client-usage-stats.json');
const usageLockPath = `${usagePath}.lock`;
const schemaCachePath = join(hubDirectory, 'schema-cache.json');
const authTokenPath = join(hubDirectory, 'auth-token');
const hubConfigPath = join(hubDirectory, 'config.json');
const hubBinaryPath = process.env.MCPHUB_BINARY ?? join(homedir(), '.local', 'bin', 'McpHub');
const daemonBaseUrl =
  process.env.MCPHUB_DAEMON_URL ?? `http://127.0.0.1:${process.env.MCPHUB_PORT || 24680}`;
// Cette conversation : un client McpHub est lancé par conversation (ou par fenêtre, selon
// l'application de l'agent). Le démon la transmet aux serveurs qu'il partage entre toutes, pour
// qu'un navigateur piloté sache à quelle conversation est chaque onglet.
const sessionId = randomUUID();
// Déclarée dès la connexion : le démon sait qu'elle vit toujours après une reconnexion, même
// sans nouvel appel d'outil, et n'annonce pas sa fin aux serveurs.
const daemonSseUrl = new URL('/sse', daemonBaseUrl);
daemonSseUrl.searchParams.set('session', sessionId);
const daemonApiUrl = new URL('/api/servers', daemonBaseUrl);

// Cursor limite un appel d'outil à quelques minutes ; on laisse une marge large
// mais bornée pour ne jamais laisser une requête pendre indéfiniment.
const childCallTimeoutMs = Number(process.env.MCPHUB_CALL_TIMEOUT_MS ?? 600_000);
const daemonProbeTimeoutMs = 1_500;
// Délai au-delà duquel un appel reçoit une réponse d'attente au lieu de laisser le
// client MCP le couper, et nombre de résultats terminés gardés en attente de lecture.
const answerBeforeMs = Number(process.env.MCPHUB_ANSWER_BEFORE_MS ?? 50_000);
if (!Number.isFinite(answerBeforeMs) || answerBeforeMs < 100) {
  throw new Error(
    `Invalid MCPHUB_ANSWER_BEFORE_MS "${process.env.MCPHUB_ANSWER_BEFORE_MS}": expected a number of milliseconds, 100 or more.`
  );
}
// Délai de chaque appel d'un lot : sous celui de la réponse d'attente, pour que le lot rende ses
// réponses prêtes avant que l'attente ne le recouvre tout entier.
const batchCallBeforeMs = Math.round(answerBeforeMs * 0.8);
const pendingCallLimit = 20;
const daemonRetryIntervalMs = Number(process.env.MCPHUB_DAEMON_RETRY_MS ?? 60_000);
const usageFlushDelayMs = 2_000;
// Verrou du fichier de statistiques : attente maximale, et âge au-delà duquel il est abandonné.
const usageLockWaitMs = 2_000;
const usageLockStaleMs = 5_000;
const unknownSuggestionCount = 5;
// Au-delà, le texte d'un résultat est coupé et le reste se lit par poignée.
const defaultResultMaxChars = Number(process.env.MCPHUB_RESULT_MAX_CHARS ?? 60_000);
// Plus petite coupe d'un résultat : en dessous, la note qui dit comment lire la suite prendrait plus de place que le texte gardé.
const resultMaxCharsFloor = 1_000;
if (!Number.isInteger(defaultResultMaxChars) || defaultResultMaxChars < 1_000) {
  throw new Error(
    `MCPHUB_RESULT_MAX_CHARS="${process.env.MCPHUB_RESULT_MAX_CHARS}" is invalid: use an integer of at least 1000.`
  );
}
const storedResultLimit = 16;
// Au-delà, un résultat en lignes rappelle à l'agent fields et max_rows.
const shapingHintMinChars = 8_000;
const hubLocalServer = 'mcphub';

const cursorCatalogDescriptionLimit = 200;
// Nom du serveur dans la config MCP du client : Claude Code préfixe chaque
// outil par mcp__<nom>__.
const hubServerName = 'McpHub';

// Serveurs de mémoire reconnus sans réglage. `settings.memory` de config.json désigne un autre
// serveur, ou remplace un de ces champs.
// `injectionTrace` : fichier où un hook de début de session note, par dossier, l'heure de sa
// dernière injection réussie. `injectedArguments` : arguments de l'appel réduit fait quand la
// mémoire est déjà dans le contexte (sa réponse JSON porte `episodes`).
const memoryPresets = [
  {
    server: 'MemoryPilot',
    tool: 'recall',
    arguments: { mode: 'safe', compact: true },
    injectedArguments: { episodes_only: true },
    // À côté de MEMORYPILOT_DB quand il est défini (tests), sinon dans state/
    // (MemoryPilot --migrate-layout), sinon à la racine pour une installation pas encore rangée.
    injectionTrace: ((root) =>
      process.env.MEMORYPILOT_DB
        ? join(dirname(process.env.MEMORYPILOT_DB), 'session-hook-injections.json')
        : existsSync(join(root, 'state'))
          ? join(root, 'state', 'session-hook-injections.json')
          : join(root, 'session-hook-injections.json'))(join(homedir(), '.MemoryPilot'))
  }
];
// Au-delà, la session a pu être compactée ou reprise ailleurs : recall complet.
const hookInjectionMaxAgeMs = 10 * 60_000;

// Dossier des skills, comme le démon le résout (src/agents/layout.rs), lu au démarrage.
const agentsDirectory = resolveAgentsDirectory({
  env: process.env,
  hubDirectory,
  homeDirectory: homedir()
});
// Le serveur MCP démarre sans attendre la lecture des skills (un client qui attend plus de 3 s
// un serveur stdio peut ne pas l'interroger). Un skills/list arrivé avant la fin de cette
// lecture l'attend, pas plus longtemps que ce délai : au-delà il reçoit ce qui est lu.
const skillsFirstReadWaitMs = 10_000;

// Alias historiques d'un projet : chacun épingle un argument d'un serveur, comme le ferait
// `pinnedArgs`. Sans l'alias, l'argument est refusé (aucune valeur n'est déclarée).
const aliasPins = [
  { alias: 'supabaseProjectId', label: 'Supabase project', servers: ['supabase'], argument: 'project_id' },
  {
    alias: 'appStoreAppId',
    label: 'App Store app',
    servers: ['app-store-connect', 'appstore-operator'],
    argument: 'appId'
  },
  // mcphub_call et mcphub_batch ne contrôlent que add_project, comme ils l'ont toujours fait.
  {
    alias: 'cloudflareProject',
    label: 'Cloudflare project',
    servers: ['cf-orchestrator'],
    argument: 'cf_project_name',
    tools: ['add_project']
  }
];

// projects.json est relu dès qu'il change (date et taille) : une règle ajoutée ou
// corrigée s'applique à l'appel suivant, sans relancer le client.
let projectsConfig = { projects: {} };
let serverOwners = new Map();
/** @type {WeakMap<object, Map<string, { server: string, pins: object[] }>>} */
let projectPins = new WeakMap();
let projectsFingerprint;
// Serveurs de config.json que le démon ouvre dans le dossier de tout client : marqués
// "scope": "global", ou à compte (leur config attend un ${SECRET}, que le coffre du client
// fournit). Simple pré-filtre : le démon applique le garde-fou et reste l'autorité.
let tenantOpenServers = new Set();
let hubConfigFingerprint;
await refreshProjects();

/** @type {{ client: Client, transport: 'daemon' | 'stdio' } | undefined} */
let hubConnection;
/** @type {Promise<{ client: Client, transport: 'daemon' | 'stdio' }> | undefined} */
let hubConnecting;
let hubCallsInFlight = 0;
let lastDaemonProbeAt = 0;
/** @type {Map<string, Promise<{ memory?: string, memoryError?: string }>>} */
const pendingBootstraps = new Map();

// Plusieurs fenêtres partagent client-usage-stats.json : chacune ne garde en mémoire que ce
// qu'elle a compté depuis sa dernière écriture, et l'ajoute aux totaux du fichier.
const usageCounters = [
  'calls',
  'searches',
  'batches',
  'bootstrapCalls',
  'suggestionsServed',
  'runs',
  'runCalls',
  'childResultBytes'
];

function emptyUsage() {
  return {
    ...Object.fromEntries(usageCounters.map((counter) => [counter, 0])),
    // Sans prototype : un nom de serveur vient de l'agent et sert de clé.
    byServer: Object.create(null),
    // Par jour (UTC) puis par serveur : ce que l'onglet Statistiques du tableau de bord trace.
    byDay: Object.create(null)
  };
}

// Jours gardés dans client-usage-stats.json : au-delà, les plus anciens sortent du fichier.
const usageDaysKept = 400;
// Ce qu'un script mcphub_run rend à l'agent : compté à part, ses appels ne sont pas dans le contexte.
const runUsageKey = 'mcphub_run';

const usageDay = () => new Date().toISOString().slice(0, 10);

/** Le jour courant dans `target.byDay`, créé au besoin. */
function dayUsage(target, day) {
  return (target.byDay[day] ??= { conversations: 0, servers: Object.create(null) });
}

// What a search put in the agent's context: counted apart from the servers' calls.
function recordSearchUsage(result) {
  const day = dayUsage(usage, usageDay());
  const searches = (day.searches ??= { count: 0, tokens: 0 });
  searches.count += 1;
  searches.tokens += resultTokens(result);
}

// Measured once tools are registered (below); declared here so usage code can read it.
let hubCatalog;

// Sessions noted per day, at most: past it, a new session is not noted (Savings says so).
const sessionsPerDayKept = 500;

/**
 * The servers this session called today, for the Savings tab: what a conversation would have
 * loaded had those servers been connected directly. Names only.
 */
function recordSessionServer(day, server) {
  // A script's own line: the servers it called are noted under their own names.
  if (server === runUsageKey) return;
  const sessions = (day.sessions ??= Object.create(null));
  if (!sessions[sessionId]) {
    if (Object.keys(sessions).length >= sessionsPerDayKept) return;
    sessions[sessionId] = [];
  }
  if (!sessions[sessionId].includes(server)) sessions[sessionId].push(server);
}

/**
 * What McpHub's own tools put in the client's catalog today, as measured from tools/list
 * (bytes): Savings subtracts it from what the direct servers would have cost.
 */
function stampHubCatalog(day) {
  if (!hubCatalog) return;
  day.hubCatalog = { ...hubCatalog };
}

function recordDayUsage(server, tokens, rawTokens) {
  const day = dayUsage(usage, usageDay());
  const entry = (day.servers[server] ??= { calls: 0, tokens: 0, rawTokens: 0 });
  entry.calls += 1;
  entry.tokens += tokens;
  entry.rawTokens += rawTokens;
  recordSessionServer(day, server);
  stampHubCatalog(day);
}

const countOf = (value) => (Number.isFinite(value) && value > 0 ? value : 0);

/** Les jetons d'un serveur : ceux comptés image comprise, plus octets / 4 pour les appels plus anciens. */
function approximateTokens(resultBytes, tokens, tokenBytes) {
  return Math.round(countOf(tokens) + Math.max(0, countOf(resultBytes) - countOf(tokenBytes)) / 4);
}

/** Gain de la réduction des résultats ; vide tant qu'aucune taille brute n'a été comptée. */
function shapingSavings(rawBytes, deliveredBytes) {
  if (!countOf(rawBytes)) return {};
  const savedBytes = Math.max(0, rawBytes - deliveredBytes);
  return {
    rawBytes,
    savedBytes,
    savedPercent: Math.round((savedBytes / rawBytes) * 1000) / 10,
    approximateTokensSaved: Math.round(savedBytes / 4)
  };
}

function addUsage(target, added) {
  for (const counter of usageCounters) target[counter] += countOf(added?.[counter]);
  for (const [server, entry] of Object.entries(added?.byServer ?? {})) {
    const total = (target.byServer[server] ??= { calls: 0, resultBytes: 0 });
    total.calls += countOf(entry?.calls);
    total.resultBytes += countOf(entry?.resultBytes);
    // Comptés ensemble, appel par appel : le gain ne mélange pas d'anciens appels sans taille brute.
    total.rawBytes = countOf(total.rawBytes) + countOf(entry?.rawBytes);
    total.measuredBytes = countOf(total.measuredBytes) + countOf(entry?.measuredBytes);
    // Jetons comptés image comprise, et les octets des appels qu'ils couvrent ; les plus anciens restent à octets / 4.
    total.tokens = countOf(total.tokens) + countOf(entry?.tokens);
    total.tokenBytes = countOf(total.tokenBytes) + countOf(entry?.tokenBytes);
  }
  for (const [day, addedDay] of Object.entries(added?.byDay ?? {})) {
    if (!/^\d{4}-\d{2}-\d{2}$/.test(day)) continue;
    const total = dayUsage(target, day);
    total.conversations += countOf(addedDay?.conversations);
    let sessionCount = Object.keys(total.sessions ?? {}).length;
    for (const [session, servers] of Object.entries(addedDay?.sessions ?? {})) {
      if (!Array.isArray(servers)) continue;
      const sessions = (total.sessions ??= Object.create(null));
      if (!sessions[session]) {
        if (sessionCount >= sessionsPerDayKept) continue;
        sessionCount += 1;
      }
      const kept = (sessions[session] ??= []);
      for (const server of servers) {
        if (typeof server === 'string' && !kept.includes(server)) kept.push(server);
      }
    }
    const hub = addedDay?.hubCatalog;
    if (hub && ['fullBytes', 'nameBytes', 'routingBytes'].every((key) => Number.isFinite(hub[key]))) {
      total.hubCatalog = { fullBytes: hub.fullBytes, nameBytes: hub.nameBytes, routingBytes: hub.routingBytes };
    }
    if (addedDay?.searches) {
      const searches = (total.searches ??= { count: 0, tokens: 0 });
      searches.count += countOf(addedDay.searches.count);
      searches.tokens += countOf(addedDay.searches.tokens);
    }
    for (const [server, entry] of Object.entries(addedDay?.servers ?? {})) {
      const sum = (total.servers[server] ??= { calls: 0, tokens: 0, rawTokens: 0 });
      sum.calls += countOf(entry?.calls);
      sum.tokens += countOf(entry?.tokens);
      sum.rawTokens += countOf(entry?.rawTokens);
    }
  }
  return target;
}

/** Ne garde que les `usageDaysKept` jours les plus récents. */
function pruneUsageDays(totals) {
  const days = Object.keys(totals.byDay).sort();
  for (const day of days.slice(0, Math.max(0, days.length - usageDaysKept))) delete totals.byDay[day];
  return totals;
}

async function readUsageTotals() {
  const stored = await readJson(usagePath, {});
  return {
    ...addUsage(emptyUsage(), stored),
    startedAt: typeof stored?.startedAt === 'string' ? stored.startedAt : new Date().toISOString()
  };
}

let usage = emptyUsage();

async function readJson(path, fallback) {
  try {
    return JSON.parse(await readFile(path, 'utf8'));
  } catch {
    return fallback;
  }
}

// Sans fichier, aucune politique de projet. Un fichier illisible est une
// erreur : l'ignorer lèverait en silence les restrictions qu'il impose.
async function readProjects(path) {
  try {
    return JSON.parse(await readFile(path, 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return { projects: {} };
    throw new Error(`Invalid McpHub projects file ${path}: ${error.message}`);
  }
}

async function readProjectsFingerprint() {
  try {
    const { mtimeMs, size } = await stat(projectsPath);
    return `${mtimeMs}:${size}`;
  } catch (error) {
    if (error.code === 'ENOENT') return 'absent';
    throw new Error(`Invalid McpHub projects file ${projectsPath}: ${error.message}`);
  }
}

// Un fichier devenu invalide fait échouer chaque appel jusqu'à sa correction :
// garder l'ancienne politique masquerait l'erreur.
async function refreshTenantOpenServers() {
  let fingerprint;
  try {
    const { mtimeMs, size } = await stat(hubConfigPath);
    fingerprint = `${mtimeMs}:${size}`;
  } catch {
    fingerprint = 'absent';
  }
  if (fingerprint === hubConfigFingerprint) return;
  // Fichier absent ou illisible : rien n'est ouvert aux clients au-delà de leurs déclarations.
  const config = fingerprint === 'absent' ? {} : await readJson(hubConfigPath, {});
  const servers = config?.mcpServers ?? config?.servers ?? config ?? {};
  tenantOpenServers = new Set(
    Object.entries(servers)
      .filter(
        ([, entry]) =>
          entry &&
          typeof entry === 'object' &&
          entry.disabled !== true &&
          (entry.scope === 'global' || JSON.stringify(entry).includes('${'))
      )
      .map(([name]) => name)
  );
  hubConfigFingerprint = fingerprint;
}

async function refreshProjects() {
  await refreshTenantOpenServers();
  const fingerprint = await readProjectsFingerprint();
  if (fingerprint === projectsFingerprint) return;
  const config = await readProjects(projectsPath);
  const owners = buildServerOwners(config.projects);
  const pins = new WeakMap(
    Object.entries(config.projects).map(([name, project]) => [project, buildProjectPins(name, project)])
  );
  projectsConfig = config;
  serverOwners = owners;
  projectPins = pins;
  projectsFingerprint = fingerprint;
}

// Nom de serveur comparé comme le démon le résout : ni la casse, ni les tirets,
// ni les underscores, ni les espaces ne permettent de contourner une règle.
function serverKey(server) {
  return String(server ?? '').toLowerCase().replace(/[-_ ]/g, '');
}

// Un serveur rattaché à un client (ownedServers) n'appartient qu'à un projet :
// deux propriétaires rendraient la règle ambiguë.
function buildServerOwners(projects) {
  const owners = new Map();
  for (const [name, config] of Object.entries(projects)) {
    const owned = config.ownedServers ?? [];
    if (!Array.isArray(owned)) {
      throw new Error(`Invalid McpHub projects file ${projectsPath}: "${name}".ownedServers must be an array.`);
    }
    for (const server of owned) {
      const previous = owners.get(serverKey(server));
      if (previous) {
        throw new Error(
          `Invalid McpHub projects file ${projectsPath}: server "${server}" is owned by both "${previous}" and "${name}".`
        );
      }
      owners.set(serverKey(server), name);
    }
  }
  return owners;
}

// Nom d'argument comparé comme le moteur de mcphub_run le compare : `project_id`,
// `projectId` et `Project-ID` désignent le même argument.
function argumentKey(name) {
  return String(name).replace(/[^A-Za-z0-9]/g, '').toLowerCase();
}

// Arguments épinglés d'un projet, par serveur : `pinnedArgs` (n'importe quel serveur,
// n'importe quel argument) et les alias historiques, vérifiés par le même contrôle dans
// mcphub_call, mcphub_batch et, transmis au moteur, mcphub_run.
function buildProjectPins(projectName, projectConfig) {
  const invalid = (reason) =>
    new Error(`Invalid McpHub projects file ${projectsPath}: "${projectName}".pinnedArgs ${reason}`);
  const isObject = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
  const servers = new Map();
  const pinsOf = (server) => {
    const key = serverKey(server);
    if (!servers.has(key)) servers.set(key, { server, pins: [] });
    return servers.get(key).pins;
  };

  const declared = projectConfig.pinnedArgs ?? {};
  if (!isObject(declared)) throw invalid('must be an object of { "server": { "argument": value } }.');
  for (const [server, pinned] of Object.entries(declared)) {
    if (!serverKey(server) || !isObject(pinned)) {
      throw invalid(`must map server "${server}" to an object of { "argument": value }.`);
    }
    if (servers.has(serverKey(server))) {
      throw invalid(`names server "${server}" twice (case, "-", "_" and spaces do not count).`);
    }
    const pins = pinsOf(server);
    for (const [argument, value] of Object.entries(pinned)) {
      const key = argumentKey(argument);
      if (!key || !['string', 'number', 'boolean'].includes(typeof value)) {
        throw invalid(`must pin "${server}"."${argument}" to a string, a number or a boolean.`);
      }
      if (pins.some((pin) => pin.key === key)) {
        throw invalid(`names argument "${argument}" of server "${server}" twice (case and separators do not count).`);
      }
      pins.push({ argument, key, value, declared: true, source: `pinnedArgs.${server}.${argument}` });
    }
  }

  const aliases = projectConfig.aliases ?? {};
  for (const { alias, label, servers: aliasServers, argument, tools } of aliasPins) {
    const value = aliases[alias];
    for (const server of aliasServers) {
      const pins = pinsOf(server);
      const key = argumentKey(argument);
      const explicit = pins.find((pin) => pin.key === key);
      if (explicit && value && explicit.value !== value) {
        throw invalid(
          `pins "${server}"."${explicit.argument}" to ${JSON.stringify(explicit.value)} while aliases.${alias} says ${JSON.stringify(value)}: keep one of the two.`
        );
      }
      if (explicit) continue;
      pins.push({ argument, key, value, declared: Boolean(value), source: `aliases.${alias}`, alias, label, tools });
    }
  }
  return servers;
}

// Première valeur d'un argument épinglé qui contredit le projet, à n'importe quelle
// profondeur (même règle que le moteur de mcphub_run). Un argument absent ou null passe :
// l'appel part tel quel, rien n'est ajouté.
function pinnedMismatch(value, pin) {
  if (Array.isArray(value)) {
    for (const item of value) {
      const found = pinnedMismatch(item, pin);
      if (found) return found;
    }
    return undefined;
  }
  if (value === null || typeof value !== 'object') return undefined;
  for (const [name, child] of Object.entries(value)) {
    if (argumentKey(name) === pin.key && child !== null && child !== undefined) {
      if (!pin.declared || child !== pin.value) return { name, value: child };
    }
    const found = pinnedMismatch(child, pin);
    if (found) return found;
  }
  return undefined;
}

// Formes de comparaison (argumentKey) des arguments épinglés d'un serveur pour ce projet,
// limités ou non à certains outils.
function pinnedArgumentKeys(projectConfig, server) {
  if (!projectConfig) return [];
  return (projectPins.get(projectConfig)?.get(serverKey(server))?.pins ?? []).map((pin) => pin.key);
}

function describeValue(value) {
  const text = JSON.stringify(value) ?? String(value);
  const kind = Array.isArray(value) ? 'array' : typeof value;
  return `${text.length > 80 ? `${text.slice(0, 80)}…` : text} (${kind})`;
}

function pinRefusal(pin, found, server, projectName) {
  if (!pin.declared) {
    return `No ${pin.label} is declared for ${projectName}: add aliases.${pin.alias} to this project in ${projectsPath} (read again on the next call).`;
  }
  const fix = `Pass ${describeValue(pin.value)} or leave "${found.name}" out; the value comes from ${pin.source} of this project in ${projectsPath}.`;
  if (pin.alias) return `${pin.label} mismatch for ${projectName}: expected ${pin.value}. ${fix}`;
  return `Argument "${found.name}" of server "${server}" is pinned for project "${projectName}": got ${describeValue(found.value)}. ${fix}`;
}

// ---------------------------------------------------------------------------
// Statistiques d'usage : une écriture disque toutes les 2 s au plus, plus un
// flush à la sortie, au lieu de deux écritures synchrones par appel.
// ---------------------------------------------------------------------------

let usageDirty = false;
let usageFlushTimer;
let usageFlushing = Promise.resolve();

function markUsageDirty() {
  usageDirty = true;
  if (usageFlushTimer) return;
  usageFlushTimer = setTimeout(() => {
    usageFlushTimer = undefined;
    void flushUsage();
  }, usageFlushDelayMs);
  usageFlushTimer.unref?.();
}

// Ce que l'agent reçoit réellement d'un serveur, après réduction du résultat (c'est ce volume
// qui entre dans son contexte), et ce que le serveur avait renvoyé avant réduction.
function recordServerUsage(server, raw, delivered) {
  // Un nom de serveur inconnu (faute de frappe) n'est pas un serveur : rien à attribuer.
  if (raw?.isError && unknownServerPattern.test(extractText(raw))) return;
  const entry = (usage.byServer[server] ??= {
    calls: 0,
    resultBytes: 0,
    rawBytes: 0,
    measuredBytes: 0,
    tokens: 0,
    tokenBytes: 0
  });
  const deliveredBytes = Buffer.byteLength(JSON.stringify(delivered) ?? '');
  entry.calls += 1;
  entry.resultBytes += deliveredBytes;
  const deliveredTokens = resultTokens(delivered);
  entry.tokens = countOf(entry.tokens) + deliveredTokens;
  entry.tokenBytes = countOf(entry.tokenBytes) + deliveredBytes;
  entry.rawBytes += Buffer.byteLength(JSON.stringify(raw) ?? '');
  entry.measuredBytes += deliveredBytes;
  recordDayUsage(server, deliveredTokens, Math.max(deliveredTokens, resultTokens(raw)));
  markUsageDirty();
}

async function withUsageLock(task) {
  const deadline = Date.now() + usageLockWaitMs;
  for (;;) {
    try {
      await (await open(usageLockPath, 'wx', 0o600)).close();
      break;
    } catch (error) {
      if (error?.code !== 'EEXIST') throw error;
      const lock = await stat(usageLockPath).catch(() => undefined);
      if (!lock) continue;
      if (Date.now() - lock.mtimeMs > usageLockStaleMs) {
        // Une fenêtre arrêtée pendant son écriture a laissé le verrou.
        await unlink(usageLockPath).catch(() => {});
        continue;
      }
      if (Date.now() > deadline) throw new Error('client-usage-stats.json is locked by another window');
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
  }
  try {
    return await task();
  } finally {
    await unlink(usageLockPath).catch(() => {});
  }
}

async function mergeUsageIntoFile() {
  // Échangé avant toute attente : ce qui est compté pendant l'écriture part à la suivante.
  const counted = usage;
  usage = emptyUsage();
  try {
    await withUsageLock(async () => {
      const totals = pruneUsageDays(addUsage(await readUsageTotals(), counted));
      const temporaryPath = `${usagePath}.${process.pid}.tmp`;
      try {
        await writeFile(temporaryPath, `${JSON.stringify(totals, null, 2)}\n`, { mode: 0o600 });
        await rename(temporaryPath, usagePath);
      } catch (error) {
        await unlink(temporaryPath).catch(() => {});
        throw error;
      }
    });
  } catch {
    // Les statistiques ne doivent jamais faire échouer un appel d'outil : ce qui
    // n'a pas pu être écrit reste compté pour la prochaine écriture.
    addUsage(usage, counted);
    usageDirty = true;
  }
}

function flushUsage() {
  if (!usageDirty) return usageFlushing;
  usageDirty = false;
  usageFlushing = usageFlushing.then(mergeUsageIntoFile);
  return usageFlushing;
}

// Totaux de toutes les fenêtres, plus ce que celle-ci n'a pas encore pu écrire.
async function readSharedUsage() {
  await flushUsage();
  return addUsage(await readUsageTotals(), usage);
}

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.once(signal, () => {
    void flushUsage().finally(() => process.exit(0));
  });
}
process.stdin.once('close', () => {
  void flushUsage().finally(() => process.exit(0));
});

// ---------------------------------------------------------------------------
// Helpers MCP
// ---------------------------------------------------------------------------

function textResult(value, isError = false) {
  const text = typeof value === 'string' ? value : JSON.stringify(value);
  return {
    content: [{ type: 'text', text }],
    ...(isError ? { isError: true } : {})
  };
}

function extractText(result) {
  return (result.content ?? [])
    .filter((item) => item.type === 'text')
    .map((item) => item.text)
    .join('\n');
}

// Une erreur JSON-RPC du hub, un délai ou une fermeture gardent le préfixe que le SDK 1.x
// leur donnait : l'agent lit le même texte qu'avant.
const legacySdkErrorCodes = new Map([
  [SdkErrorCode.ConnectionClosed, -32000],
  [SdkErrorCode.RequestTimeout, -32001]
]);

function errorMessage(error) {
  if (error instanceof ProtocolError) return `MCP error ${error.code}: ${error.message}`;
  if (error instanceof SdkError && legacySdkErrorCodes.has(error.code)) {
    return `MCP error ${legacySdkErrorCodes.get(error.code)}: ${error.message}`;
  }
  return error instanceof Error ? error.message : String(error);
}

// ---------------------------------------------------------------------------
// Résultats allégés : le texte des outils enfants est le premier poste de
// tokens. Sur un résultat JSON réussi, on retire les champs null ou vides, on
// applique fields et max_rows, puis on coupe au-delà de max_chars en gardant
// le texte complet lisible par morceaux (server "mcphub", tool "read_result").
// raw: true renvoie le résultat de l'enfant tel quel.
// ---------------------------------------------------------------------------

const shapingFields = {
  fields: z
    .array(z.string())
    .min(1)
    .optional()
    .describe('Keep only these keys in each row of a JSON result.'),
  max_rows: z
    .number()
    .int()
    .optional()
    .describe('Keep only the first rows of each JSON array of the result (at least 1).'),
  max_chars: z
    .number()
    .int()
    .optional()
    .describe(`Cut the result text beyond this size; the rest stays readable by handle (at least ${resultMaxCharsFloor}).`),
  format: z
    .enum(['json', 'toon', 'csv'])
    .optional()
    .describe('toon writes a JSON result as TOON: each list of rows as one header line plus one line per row. csv is the most compact for a plain list of rows: one header line, one line per row.'),
  raw: z
    .boolean()
    .optional()
    .describe('Return the child result untouched (no pruning, no cut).')
};

// Un réglage de réponse hors limites est ramené à la limite, avec une note : refuser tout
// l'appel pour un réglage qui ne sert qu'à réduire la réponse coûtait un aller-retour.
function boundedShaping(value, floor, name, notes) {
  if (value === undefined || value >= floor) return value;
  notes.push(`${name} ${value} raised to ${floor}, its minimum.`);
  return floor;
}

function pickShaping({ fields, max_rows, max_chars, format, raw }) {
  return { fields, max_rows, max_chars, format, raw };
}

/** @type {Map<string, { text: string, server: string }>} poignée → texte complet, les plus anciens sortent en premier */
const storedResults = new Map();
let storedResultSequence = 0;

function storeFullResult(text, server) {
  storedResultSequence += 1;
  const handle = `r${storedResultSequence}`;
  storedResults.set(handle, { text, server });
  while (storedResults.size > storedResultLimit) {
    storedResults.delete(storedResults.keys().next().value);
  }
  return handle;
}

function isHighSurrogate(code) {
  return code >= 0xd800 && code <= 0xdbff;
}

function isLowSurrogate(code) {
  return code >= 0xdc00 && code <= 0xdfff;
}

// Coupe sans séparer une paire de substitution UTF-16 : la paire de fin est
// laissée au morceau suivant, sauf si le morceau en serait vide.
function sliceText(text, start, length) {
  let end = Math.min(text.length, start + length);
  if (end < text.length && isHighSurrogate(text.charCodeAt(end - 1))) {
    end += end - 1 === start ? 1 : -1;
  }
  return text.slice(start, end);
}

function pruneEmpty(value) {
  if (Array.isArray(value)) return value.map(pruneEmpty);
  if (value === null || typeof value !== 'object') return value;
  return Object.fromEntries(
    Object.entries(value)
      .filter(([, child]) => child !== null && child !== '')
      .map(([key, child]) => [key, pruneEmpty(child)])
  );
}

function isRow(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

// Les « lignes » d'un résultat : le tableau racine, ou chaque tableau d'objets
// porté par une clé de l'objet racine ({ projects: [...] }, { data: [...] }).
function shapeRows(value, { fields, max_rows }, notes) {
  const shapeArray = (rows, label) => {
    let shaped = rows;
    if (max_rows && shaped.length > max_rows) {
      notes.push(`${label}: kept ${max_rows} of ${shaped.length} rows (max_rows).`);
      shaped = shaped.slice(0, max_rows);
    }
    if (fields) {
      shaped = shaped.map((row) =>
        isRow(row)
          ? Object.fromEntries(fields.filter((key) => key in row).map((key) => [key, row[key]]))
          : row
      );
    }
    return shaped;
  };

  if (Array.isArray(value)) return shapeArray(value, 'result');
  const hasRows = (child) => Array.isArray(child) && child.some(isRow);
  if (!isRow(value) || !Object.values(value).some(hasRows)) {
    notes.push('fields and max_rows ignored: no array of rows at the root of this result.');
    return value;
  }
  return Object.fromEntries(
    Object.entries(value).map(([key, child]) => [key, hasRows(child) ? shapeArray(child, key) : child])
  );
}

// Un entier de 16 chiffres ou plus (identifiant X, TikTok, Stripe) perd sa
// précision dans un aller-retour JSON.parse / JSON.stringify, un décimal de plus
// de 17 chiffres significatifs aussi, et un exposant hors plage (1e400) y devient
// null : le résultat qui en contient un n'est pas réécrit. Les chiffres après la
// virgule d'un décimal ordinaire (un score 0.29741863075196406) ne comptent pas
// comme ceux d'un identifiant.
function hasUnsafeNumber(text) {
  let inString = false;
  let inNumber = false;
  let integerDigits = 0;
  let significant = 0;
  let inFraction = false;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    if (inString) {
      if (code === 0x5c) index += 1;
      else if (code === 0x22) inString = false;
      continue;
    }
    if (code >= 0x30 && code <= 0x39) {
      if (!inNumber) {
        inNumber = true;
        integerDigits = 0;
        significant = 0;
        inFraction = false;
      }
      if (!inFraction) integerDigits += 1;
      if (significant > 0 || code !== 0x30) significant += 1;
      if (integerDigits >= 16 || significant > 17) return true;
    } else if (code === 0x2e && inNumber && !inFraction) {
      inFraction = true;
    } else if ((code === 0x65 || code === 0x45) && inNumber) {
      return true;
    } else {
      inNumber = false;
      if (code === 0x22) inString = true;
    }
  }
  return false;
}

// Nombre de lignes du plus grand tableau de lignes du résultat (voir shapeRows).
function countRows(value) {
  const rowsOf = (child) => (Array.isArray(child) && child.some(isRow) ? child.length : 0);
  if (Array.isArray(value)) return rowsOf(value);
  if (!isRow(value)) return 0;
  return Math.max(0, ...Object.values(value).map(rowsOf));
}

function parseJsonContainer(text) {
  const first = text.trimStart()[0];
  if (first !== '{' && first !== '[') return undefined;
  if (hasUnsafeNumber(text)) return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function shapeText(text, shaping, notes, server) {
  let shaped = text;
  let json = parseJsonContainer(text);
  if (json !== undefined) {
    json = pruneEmpty(json);
    if (shaping.fields || shaping.max_rows !== undefined) {
      json = shapeRows(json, { ...shaping, max_rows: boundedShaping(shaping.max_rows, 1, 'max_rows', notes) }, notes);
    }
    shaped = JSON.stringify(json);
    const rows = shaping.fields || shaping.max_rows ? 0 : countRows(json);
    if (rows > 1 && shaped.length >= shapingHintMinChars) {
      notes.push(
        `Large result: ${shaped.length} chars for ${rows} rows. Next time pass fields (keys to keep) and max_rows to this call.`
      );
    }
    if (shaping.format === 'toon') {
      shaped = encodeToon(json);
      json = undefined;
    } else if (shaping.format === 'csv') {
      const csv = encodeCsv(json);
      if (csv === undefined) {
        notes.push('csv needs a list of rows (or an object holding one): sent as JSON.');
      } else {
        shaped = csv;
        json = undefined;
      }
    }
  } else if (/^\s*[{[]/.test(text)) {
    // Du JSON que McpHub ne réécrit pas (nombre de 16 chiffres ou plus, texte coupé ou invalide) :
    // il ressort tel quel, donc sans nettoyage non plus.
    if (shaping.format && shaping.format !== 'json') {
      notes.push(`format ${shaping.format} not applied: this JSON holds a number too large to rewrite safely, or is not complete.`);
    }
  } else {
    const quiet = removeTerminalNoise(text);
    if (quiet.length < text.length) {
      notes.push(`Terminal noise removed (${text.length - quiet.length} chars: colour codes, progress redraws, long lines repeated in a row). raw: true gives the original.`);
      shaped = quiet;
    }
  }
  const limit = boundedShaping(shaping.max_chars, resultMaxCharsFloor, 'max_chars', notes) ?? defaultResultMaxChars;
  if (shaped.length <= limit) return { text: shaped, json };

  const handle = storeFullResult(shaped, server);
  const head = sliceText(shaped, 0, limit);
  notes.push(
    `Result cut at ${head.length} of ${shaped.length} chars. To find something in the rest without reading it all: mcphub_call server "mcphub", tool "search_result", arguments {"handle":"${handle}","query":"words to find"}. To read on: tool "read_result", arguments {"handle":"${handle}","offset":${head.length}}.`
  );
  return { text: head, json: undefined };
}

// ---------------------------------------------------------------------------
// CSV : pour une liste de lignes, une ligne d'en-tête puis une ligne par
// enregistrement. Accepte un tableau de lignes, ou un objet qui en contient un
// seul (ses autres champs passent en tête, un par ligne "# clé: valeur").
// ---------------------------------------------------------------------------

function csvCell(value) {
  if (value === undefined || value === null) return '';
  const text = typeof value === 'object' ? JSON.stringify(value) : String(value);
  return /[",\n\r]/.test(text) || text !== text.trim() ? `"${text.replace(/"/g, '""')}"` : text;
}

function encodeCsv(json) {
  let rows = json;
  const head = [];
  if (!Array.isArray(json)) {
    if (!isRow(json)) return undefined;
    const lists = Object.entries(json).filter(([, value]) => Array.isArray(value) && value.some(isRow));
    if (lists.length !== 1) return undefined;
    rows = lists[0][1];
    for (const [key, value] of Object.entries(json)) {
      // Une valeur sur plusieurs lignes passerait pour des lignes de données : elle est écrite en JSON.
      if (key !== lists[0][0]) head.push(`# ${key}: ${typeof value === 'object' || /[\n\r]/.test(String(value)) ? JSON.stringify(value) : value}`);
    }
    head.push(`# ${lists[0][0]}:`);
  }
  if (!rows.length || !rows.every(isRow)) return undefined;
  const columns = [];
  const known = new Set();
  for (const row of rows) {
    for (const key of Object.keys(row)) {
      if (!known.has(key)) {
        known.add(key);
        columns.push(key);
      }
    }
  }
  if (!columns.length) return undefined;
  return [...head, columns.map(csvCell).join(','), ...rows.map((row) => columns.map((key) => csvCell(row[key])).join(','))].join('\n');
}

// ---------------------------------------------------------------------------
// Bruit de terminal : ce qu'un écran efface et qu'un journal garde. Codes de
// couleur, barres de progression redessinées sur place (retour chariot), et
// la même longue ligne répétée cinq fois ou plus. Une ligne courte répétée
// ("0", "}", "---") est une donnée, pas du bruit : elle reste. Rien d'autre
// n'est touché : un fichier source ou un texte ordinaire ressort identique.
// ---------------------------------------------------------------------------

const ansiSequence = /\u001b\[[0-9;?]*[ -/]*[@-~]|\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)/g;
const repeatedLineMin = 5;
const repeatedLineMinChars = 20;

function removeTerminalNoise(text) {
  if (!/[\u001b\r]/.test(text) && !/\n/.test(text)) return text;
  const out = [];
  let run = 0;
  const flush = () => {
    if (run >= repeatedLineMin) {
      out.length -= run - 1;
      out.push(`[McpHub: the line above came ${run} times in a row]`);
    }
    run = 0;
  };
  for (const rawLine of text.replace(ansiSequence, '').split('\n')) {
    // Une barre de progression réécrit sa ligne : seul le dernier état compte.
    // Une fin de ligne Windows (un seul retour chariot final) n'en est pas une : elle reste.
    const body = rawLine.replace(/\r+$/, '');
    const line = body.includes('\r') ? body.split('\r').pop() : rawLine;
    if (run > 0 && line === out[out.length - 1] && line.trim().length >= repeatedLineMinChars) run += 1;
    else {
      flush();
      run = 1;
    }
    out.push(line);
  }
  flush();
  return out.join('\n');
}

// Renvoie le résultat allégé et, pour mcphub_batch, la valeur à insérer telle
// quelle (objet JSON plutôt que chaîne échappée) avec les notes à part.
function shapeChildResult(result, shaping, server) {
  if (shaping.raw || result.isError || callStatus(result) !== 'ok') {
    return { result, value: extractText(result), notes: [] };
  }
  const notes = [];
  const shapedTexts = [];
  const content = (result.content ?? []).map((item) => {
    if (item.type !== 'text') return item;
    const shapedText = shapeText(item.text, shaping, notes, server);
    shapedTexts.push(shapedText);
    return { ...item, text: shapedText.text };
  });
  const value =
    shapedTexts.length === 1 && shapedTexts[0].json !== undefined
      ? shapedTexts[0].json
      : shapedTexts.map((shapedText) => shapedText.text).join('\n');
  if (notes.length) content.push({ type: 'text', text: `[McpHub] ${notes.join(' ')}` });
  return { result: { ...result, content }, value, notes };
}

// Dans un lot, structuredContent ferait doublon avec le texte déjà mis en forme dans result :
// il n'est gardé que si l'enfant n'a renvoyé aucun texte, et passe alors par la même mise en forme.
function withStructuredText(result) {
  const hasText = (result.content ?? []).some((item) => item.type === 'text');
  const { structuredContent, ...rest } = result;
  if (hasText || structuredContent === undefined) return rest;
  return { ...rest, content: [...(result.content ?? []), { type: 'text', text: JSON.stringify(structuredContent) }] };
}

function readStoredResult({ handle, offset = 0, length }, workingDirectory) {
  const stored = typeof handle === 'string' ? storedResults.get(handle) : undefined;
  // Un serveur rattaché à un projet ne se relit pas depuis un autre dossier.
  const full = stored && ownerAllows(stored.server, workingDirectory) ? stored.text : undefined;
  if (full === undefined) {
    return textResult(
      `Unknown result handle "${handle}": handles live in this McpHub client process and only the last ${storedResultLimit} cut results are kept. Call the tool again.`,
      true
    );
  }
  if (!Number.isInteger(offset) || offset < 0 || offset > full.length) {
    return textResult(`offset must be an integer between 0 and ${full.length}.`, true);
  }
  if (length !== undefined && (!Number.isInteger(length) || length < 1)) {
    return textResult('length must be a positive integer.', true);
  }
  if (offset > 0 && isLowSurrogate(full.charCodeAt(offset)) && isHighSurrogate(full.charCodeAt(offset - 1))) {
    return textResult(`offset ${offset} is inside a character: use ${offset - 1} or ${offset + 1}.`, true);
  }
  const chunk = sliceText(full, offset, length ?? defaultResultMaxChars);
  const next = offset + chunk.length;
  return {
    content: [
      { type: 'text', text: chunk },
      {
        type: 'text',
        text:
          next < full.length
            ? `[McpHub] chars ${offset} to ${next} of ${full.length}. Next offset: ${next}.`
            : `[McpHub] chars ${offset} to ${next} of ${full.length}. End of result.`
      }
    ]
  };
}

// Cherche dans un résultat gardé sans le relire en entier : les passages où les mots de la
// requête apparaissent, les plus complets d'abord, chacun avec sa position pour read_result.
function searchStoredResult({ handle, query, context = 200, max_matches = 8 }, workingDirectory) {
  const stored = typeof handle === 'string' ? storedResults.get(handle) : undefined;
  const full = stored && ownerAllows(stored.server, workingDirectory) ? stored.text : undefined;
  if (full === undefined) {
    return textResult(
      `Unknown result handle "${handle}": handles live in this McpHub client process and only the last ${storedResultLimit} cut results are kept. Call the tool again.`,
      true
    );
  }
  const terms = typeof query === 'string' ? [...new Set(query.toLowerCase().split(/\s+/).filter(Boolean))].slice(0, 12) : [];
  if (!terms.length) return textResult('query must be one or more words to find.', true);
  if (!Number.isInteger(context) || context < 20 || context > 2000) return textResult('context must be an integer between 20 and 2000.', true);
  if (!Number.isInteger(max_matches) || max_matches < 1 || max_matches > 50) return textResult('max_matches must be an integer between 1 and 50.', true);

  // Recherche sans tenir compte de la casse directement dans le texte : passer le texte en
  // minuscules changerait sa longueur pour certaines lettres et fausserait toutes les positions.
  // Chaque mot a son propre plafond : un mot très fréquent ne cache pas les autres.
  const hits = [];
  const hitLimitPerTerm = 5_000;
  let capped = false;
  const found = terms.map(() => false);
  terms.forEach((term, index) => {
    const pattern = new RegExp(term.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'gi');
    let count = 0;
    for (let match = pattern.exec(full); match; match = pattern.exec(full)) {
      found[index] = true;
      if (++count > hitLimitPerTerm) {
        capped = true;
        break;
      }
      hits.push({ at: match.index, end: match.index + match[0].length, index });
    }
  });
  if (!hits.length) {
    return textResult(`[McpHub] No match for ${terms.map((term) => JSON.stringify(term)).join(', ')} in the ${full.length} chars of ${handle}.`);
  }
  hits.sort((a, b) => a.at - b.at);
  // Les occurrences proches forment un passage ; un passage qui réunit plus de mots passe devant.
  const passages = [];
  for (const hit of hits) {
    const last = passages[passages.length - 1];
    if (last && hit.at - last.end <= context && hit.end - last.start <= context * 6) {
      last.end = Math.max(last.end, hit.end);
      last.terms.add(hit.index);
      last.count += 1;
    } else passages.push({ start: hit.at, end: hit.end, terms: new Set([hit.index]), count: 1 });
  }
  // Un mot rare pèse plus qu'un mot présent partout : le passage qui tient « error » passe
  // devant les milliers de passages qui ne tiennent que « the ».
  const frequency = terms.map((_, index) => hits.reduce((count, hit) => count + (hit.index === index ? 1 : 0), 0));
  const weight = (passage) => [...passage.terms].reduce((sum, index) => sum + 1 / frequency[index], 0);
  const ranked = [...passages]
    .map((passage) => ({ ...passage, weight: weight(passage) }))
    .sort((a, b) => b.terms.size - a.terms.size || b.weight - a.weight || a.start - b.start)
    .slice(0, max_matches);
  // La réponse reste petite : les meilleurs passages d'abord, jusqu'au budget ; les autres sont
  // seulement comptés. Ils sont ensuite rendus dans l'ordre du texte.
  const budget = 20_000;
  const chosen = [];
  let used = 0;
  for (const passage of ranked) {
    let from = Math.max(0, passage.start - context);
    if (from > 0 && isLowSurrogate(full.charCodeAt(from)) && isHighSurrogate(full.charCodeAt(from - 1))) from -= 1;
    const excerpt = sliceText(full, from, passage.end - from + context);
    if (chosen.length && used + excerpt.length > budget) continue;
    used += excerpt.length;
    chosen.push({ from, excerpt });
  }
  const content = chosen
    .sort((a, b) => a.from - b.from)
    .map(({ from, excerpt }) => ({ type: 'text', text: `[chars ${from} to ${from + excerpt.length}]\n${excerpt}` }));
  const missing = terms.filter((_, index) => !found[index]);
  content.push({
    type: 'text',
    text: `[McpHub] ${content.length} of ${passages.length} passages shown, ${hits.length}${capped ? '+' : ''} matches in ${full.length} chars.` +
      (missing.length ? ` Never found: ${missing.map((term) => JSON.stringify(term)).join(', ')}.` : '') +
      ' Read around one with read_result and its offset.'
  });
  return { content };
}

// ---------------------------------------------------------------------------
// Connexion au hub : daemon partagé (SSE) en priorité, McpHub stdio en secours.
//
// Le daemon `McpHub serve` (launchd) garde les serveurs enfants chauds et les
// partage entre toutes les fenêtres Cursor. Le mode stdio en spawn un jeu
// complet par fenêtre : on ne l'utilise que si le daemon est injoignable.
// ---------------------------------------------------------------------------

async function daemonReachable() {
  try {
    const token = await readAuthToken();
    const response = await fetch(daemonApiUrl, {
      headers: { Authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(daemonProbeTimeoutMs)
    });
    return response.ok;
  } catch {
    return false;
  }
}

async function readAuthToken() {
  return (await readFile(authTokenPath, 'utf8')).trim();
}

function createHubClient() {
  return new Client({ name: 'mcphub-client', version: '1.4.0' });
}

async function connectDaemon() {
  const token = await readAuthToken();
  const client = createHubClient();
  const transport = new SSEClientTransport(daemonSseUrl, {
    requestInit: { headers: { Authorization: `Bearer ${token}` } }
  });
  await client.connect(transport);
  return { client, transport: 'daemon' };
}

async function connectStdio() {
  const client = createHubClient();
  const transport = new StdioClientTransport({
    command: hubBinaryPath,
    args: ['stdio'],
    env: { ...getDefaultEnvironment(), ...instanceEnv },
    stderr: 'ignore'
  });
  await client.connect(transport);
  return { client, transport: 'stdio' };
}

async function openHubConnection() {
  lastDaemonProbeAt = Date.now();
  const connection = (await daemonReachable())
    ? await connectDaemon()
    : await connectStdio();
  connection.client.onclose = () => {
    if (hubConnection?.client === connection.client) {
      hubConnection = undefined;
      hubConnecting = undefined;
    }
  };
  connection.client.onerror = () => {
    // La reconnexion est gérée par le retry de callHubTool.
  };
  return connection;
}

function connectHub() {
  if (hubConnection) return Promise.resolve(hubConnection);
  if (!hubConnecting) {
    hubConnecting = openHubConnection()
      .then((connection) => {
        hubConnection = connection;
        return connection;
      })
      .finally(() => {
        hubConnecting = undefined;
      });
  }
  return hubConnecting;
}

async function resetHubConnection() {
  const stale = hubConnection;
  hubConnection = undefined;
  hubConnecting = undefined;
  try {
    await stale?.client.close();
  } catch {
    // Le transport est déjà indisponible.
  }
}

// Une erreur JSON-RPC renvoyée par le hub (outil inconnu, arguments invalides,
// échec métier) est une réponse valide : on ne doit ni reconnecter ni rejouer.
// Le démon répond aussi -32001 pour ses refus (« Bloque par McpHub », serveur hors
// profil) : ce sont des réponses, pas des coupures. Le délai et la fermeture constatés
// ici par le SDK sont des SdkError, jamais des ProtocolError ; seule une réponse -32000
// reste lue comme une connexion fermée, comme avec le SDK 1.x.
const connectionClosedWireCode = -32000;

function isTransportFailure(error) {
  if (!(error instanceof ProtocolError)) return true;
  return error.code === connectionClosedWireCode;
}

// La requête n'a jamais atteint le hub : transport fermé avant l'envoi, connexion
// refusée, ou session SSE inconnue (le démon la refuse avant toute exécution).
// Une coupure ou un timeout après l'envoi ne garantit rien : l'outil a pu s'exécuter.
const connectionRefusedCodes = new Set(['ECONNREFUSED', 'ENOENT', 'ENOTFOUND', 'EAI_AGAIN']);

function requestNeverReachedHub(error) {
  if (error instanceof ProtocolError) return false;
  if (
    error instanceof SdkError &&
    (error.code === SdkErrorCode.ConnectionClosed || error.code === SdkErrorCode.RequestTimeout)
  ) {
    return false;
  }
  const message = errorMessage(error);
  if (message === 'Not connected') return true;
  if (message.startsWith('Error POSTing to endpoint (HTTP 404)')) return true;
  return connectionRefusedCodes.has(error?.cause?.code ?? error?.code);
}

class UnknownOutcomeError extends Error {
  constructor(name, cause) {
    super(
      `[issue inconnue] ${name} : la requête a été envoyée au hub mais aucune réponse n'est arrivée (${errorMessage(cause)}). ` +
        "L'action a pu s'exécuter : vérifier son effet avant de relancer."
    );
    this.status = 'unknown_outcome';
  }
}

// `replaySafe` : lecture pure (recherche, recall de mémoire), rejouable même après
// une coupure. Les appels d'outils et le code mode ne sont jamais rejoués une fois
// envoyés.
// Le secours stdio lance son propre McpHub, avec sa propre copie des jetons OAuth :
// dès que le démon répond de nouveau, on le referme pour revenir au démon partagé.
async function leaveStdioFallback() {
  if (hubConnection?.transport !== 'stdio' || hubCallsInFlight > 0) return;
  if (Date.now() - lastDaemonProbeAt < daemonRetryIntervalMs) return;
  lastDaemonProbeAt = Date.now();
  if (!(await daemonReachable())) return;
  if (hubConnection?.transport !== 'stdio' || hubCallsInFlight > 0) return;
  await resetHubConnection();
}

async function callHubTool(name, args, options = {}) {
  if (options.retry !== false) await leaveStdioFallback();
  hubCallsInFlight += 1;
  try {
    return await callHubToolOnce(name, args, options);
  } finally {
    hubCallsInFlight -= 1;
  }
}

async function callHubToolOnce(name, args, { replaySafe = false, retry = true } = {}) {
  let connection;
  try {
    connection = await connectHub();
  } catch (error) {
    if (!retry) throw error;
    await resetHubConnection();
    return callHubToolOnce(name, args, { replaySafe, retry: false });
  }
  try {
    const result = await connection.client.callTool(
      { name, arguments: args },
      {
        timeout: childCallTimeoutMs,
        resetTimeoutOnProgress: true,
        maxTotalTimeout: childCallTimeoutMs
      }
    );
    usage.childResultBytes += Buffer.byteLength(JSON.stringify(result));
    markUsageDirty();
    return result;
  } catch (error) {
    if (!isTransportFailure(error)) throw error;
    await resetHubConnection();
    if (retry && (replaySafe || requestNeverReachedHub(error))) {
      return callHubToolOnce(name, args, { replaySafe, retry: false });
    }
    if (requestNeverReachedHub(error)) throw error;
    throw new UnknownOutcomeError(name, error);
  }
}

// ---------------------------------------------------------------------------
// Politique projet
// ---------------------------------------------------------------------------

// Forme de comparaison d'un dossier, comme le démon : liens symboliques résolus
// (sur le plus long ancêtre existant, le dossier pouvant ne pas exister encore)
// et, sur macOS (APFS insensible à la casse), en minuscules.
function directoryKey(path) {
  let existing = normalize(path).replace(/(.)[\\/]+$/, '$1');
  const rest = [];
  let resolved;
  for (;;) {
    try {
      resolved = join(realpathSync(existing), ...rest);
      break;
    } catch {
      const parent = dirname(existing);
      if (parent === existing) {
        resolved = normalize(path);
        break;
      }
      rest.unshift(basename(existing));
      existing = parent;
    }
  }
  resolved = resolved.replace(/(.)[\\/]+$/, '$1');
  return process.platform === 'darwin' ? resolved.toLowerCase() : resolved;
}

// `/Clients/Acme2` n'est pas dans le dossier `/Clients/Acme`.
function insideWorkspace(candidate, workspace) {
  const target = directoryKey(candidate);
  const root = directoryKey(workspace);
  return target === root || target.startsWith(root.endsWith(sep) ? root : root + sep);
}

// Le dossier (working_dir, sinon le dossier courant du client) l'emporte : le
// paramètre `project` ne sert qu'hors de tout projet, sinon il contournerait
// allowedServers et les identifiants épinglés du projet du dossier.
function resolveProject(projectName, workingDirectory) {
  assertProjectsPresentForTenants();
  const candidate = normalize(workingDirectory || process.cwd());
  const fromDirectory = Object.entries(projectsConfig.projects).find(([, config]) =>
    (config.workspaces ?? []).some((workspace) => insideWorkspace(candidate, workspace))
  );
  if (fromDirectory) {
    if (projectName && projectName !== fromDirectory[0]) {
      throw new Error(
        `Project "${projectName}" refused: ${candidate} belongs to project "${fromDirectory[0]}". Omit project, or pass working_dir inside "${projectName}".`
      );
    }
    return fromDirectory;
  }
  if (projectName && projectsConfig.projects[projectName]) {
    return [projectName, projectsConfig.projects[projectName]];
  }
  return [null, null];
}

// projects.json absent alors que des tenants existent : on ne sait plus quels
// dossiers sont isolés. Le démon refuse ces appels, le client aussi, avec la raison.
function assertProjectsPresentForTenants() {
  if (projectsFingerprint !== 'absent') return;
  let tenants;
  try {
    tenants = readdirSync(tenantsDirectory);
  } catch {
    return;
  }
  if (tenants.length === 0) return;
  throw new Error(
    `McpHub projects file ${projectsPath} is missing while tenant accounts exist in ${tenantsDirectory}: calls are refused until it is restored (backups *.avant-* next to it) or those tenants are removed (McpHub tenant rm).`
  );
}

// allowedServers: ["*"] laisse passer tous les serveurs : le projet ne garde que
// ses identifiants épinglés, et un serveur ajouté plus tard n'est pas bloqué.
function allowsEveryServer(projectConfig) {
  return !projectConfig.tenant && (projectConfig.allowedServers ?? []).includes('*');
}

function projectAllows(projectConfig, server) {
  if (allowsEveryServer(projectConfig)) return true;
  const key = serverKey(server);
  return [...allowedServersOf(projectConfig)].some((allowed) => serverKey(allowed) === key);
}

function allowedServersOf(projectConfig) {
  // Tenant : ses serveurs, les serveurs partagés et ceux que config.json ouvre à tous les
  // clients, rien d'autre (le démon applique la règle complète et reste l'autorité).
  if (projectConfig.tenant) {
    return new Set([
      ...Object.keys(projectConfig.credentials ?? {}),
      ...(projectConfig.sharedServers ?? []),
      ...tenantOpenServers,
      ...(projectConfig.ownedServers ?? [])
    ]);
  }
  return new Set([...(projectConfig.allowedServers ?? []), ...(projectConfig.ownedServers ?? [])]);
}

// Un serveur rattaché à un client ne répond que si working_dir est dans le
// dossier de ce client : ni le paramètre `project` (que le modèle peut se
// tromper à passer) ni le dossier courant du processus ne suffisent.
function ownerAllows(server, workingDirectory) {
  const owner = serverOwners.get(serverKey(server));
  if (!owner) return true;
  return Boolean(workingDirectory) && resolveProject(undefined, workingDirectory)[0] === owner;
}

function assertOwnership(server, workingDirectory) {
  if (ownerAllows(server, workingDirectory)) return;
  throw new Error(
    `Server "${server}" belongs to project "${serverOwners.get(serverKey(server))}": it only answers when working_dir is inside that project's workspace.`
  );
}

function serverVisibility(projectConfig, workingDirectory) {
  return (server) =>
    (!projectConfig || projectAllows(projectConfig, server)) && ownerAllows(server, workingDirectory);
}

function enforceProjectPolicy({ projectName, projectConfig, server, tool, args, workingDirectory }) {
  assertOwnership(server, workingDirectory);
  if (!projectConfig) return { ...args };
  if (!projectAllows(projectConfig, server)) {
    throw new Error(
      `Server "${server}" is not allowed for project "${projectName}".`
    );
  }

  const securedArgs = { ...args };
  for (const pin of projectPins.get(projectConfig)?.get(serverKey(server))?.pins ?? []) {
    // The daemon runs a tool whose name differs only by case, dashes or underscores.
    if (pin.tools && !pin.tools.some((name) => serverKey(name) === serverKey(tool))) continue;
    const found = pinnedMismatch(securedArgs, pin);
    if (found) throw new Error(pinRefusal(pin, found, server, projectName));
  }

  return securedArgs;
}

// Dans un script mcphub_run les appels partent du moteur, pas d'ici : les
// règles du projet lui sont transmises et c'est lui qui les applique à chaque
// mcp.call. Les arguments épinglés sont ceux que enforceProjectPolicy vérifie.
// `refusesArguments` : le moteur connaît `refused_args` (argument d'un alias non déclaré,
// refusé avec le message de mcphub_call). Un moteur plus ancien reçoit à la place un
// argument épinglé à null, qu'il refuse aussi, sauf pour une règle limitée à certains outils.
function runPolicyFor(projectName, projectConfig, workingDirectory, refusesArguments) {
  // Noms tels qu'écrits dans projects.json (le démon les normalise comme ici).
  const denied = Object.values(projectsConfig.projects ?? {})
    .flatMap((config) => config.ownedServers ?? [])
    .filter((server) => !ownerAllows(server, workingDirectory));
  if (!projectConfig) return denied.length ? { denied_servers: denied } : undefined;

  const perServer = (entry) =>
    Object.fromEntries(
      [...(projectPins.get(projectConfig)?.values() ?? [])]
        .map(({ server, pins }) => [server, entry(pins)])
        .filter(([, value]) => Object.keys(value).length)
    );
  const pinned = perServer((pins) =>
    Object.fromEntries(
      pins
        .filter((pin) => pin.declared || (!refusesArguments && !pin.tools))
        .map((pin) => [pin.argument, pin.declared ? pin.value : null])
    )
  );
  const refused = refusesArguments
    ? perServer((pins) =>
        pins
          .filter((pin) => !pin.declared)
          .map((pin) => ({
            argument: pin.argument,
            ...(pin.tools ? { tools: pin.tools } : {}),
            message: pinRefusal(pin, undefined, undefined, projectName)
          }))
      )
    : {};
  return {
    ...(allowsEveryServer(projectConfig)
      ? {}
      : {
          allowed_servers: [...allowedServersOf(projectConfig)].filter((server) =>
            ownerAllows(server, workingDirectory)
          )
        }),
    ...(denied.length ? { denied_servers: denied } : {}),
    ...(Object.keys(pinned).length ? { pinned_args: pinned } : {}),
    ...(Object.keys(refused).length ? { refused_args: refused } : {})
  };
}

// Un moteur plus ancien ignorerait la policy sans le dire : on ne lui confie un
// script soumis à des règles que s'il déclare savoir les appliquer.
async function daemonEnforcesRunPolicy() {
  const connection = await connectHub();
  if (connection.enforcesRunPolicy === undefined) {
    const { tools } = await connection.client.listTools();
    const run = tools.find((tool) => tool.name === 'mcphub_run');
    const policy = run?.inputSchema?.properties?.policy;
    connection.enforcesRunPolicy = Boolean(policy);
    connection.refusesRunArguments = Boolean(policy?.properties?.refused_args);
  }
  return connection.enforcesRunPolicy;
}

// Dossiers et conversation de l'appelant, transmis au démon avec chaque appel : c'est lui qui déduit
// le tenant (comptes d'un client) des dossiers et refuse tout ce qui sort de son périmètre.
function hubContext(workingDirectory) {
  const agent = callerName().trim().slice(0, 40);
  return {
    _mcphub_context: {
      ...(workingDirectory ? { working_dir: normalize(workingDirectory) } : {}),
      cwd: process.cwd(),
      session: sessionId,
      ...(agent ? { client: agent } : {})
    }
  };
}

// Tenant du dossier de l'appel (même règle que le démon : working_dir, sinon le
// dossier courant du client).
function tenantOf(workingDirectory) {
  const [, config] = resolveProject(undefined, workingDirectory || process.cwd());
  return config?.tenant;
}

// Un démon antérieur aux tenants ignorerait le dossier et utiliserait les comptes
// McpHub : depuis le dossier d'un tenant, on refuse plutôt que de fuiter.
async function daemonEnforcesTenants() {
  const connection = await connectHub();
  if (connection.enforcesTenants === undefined) {
    const { tools } = await connection.client.listTools();
    const call = tools.find((tool) => tool.name === 'mcphub_call');
    connection.enforcesTenants = Boolean(call?.inputSchema?.properties?._mcphub_context);
  }
  return connection.enforcesTenants;
}

async function assertTenantSupport(workingDirectory) {
  const tenant = tenantOf(workingDirectory);
  if (tenant && !(await daemonEnforcesTenants())) {
    throw new Error(
      `This folder belongs to tenant "${tenant}" but the running McpHub daemon is too old to isolate tenant accounts. Update McpHub before calling any server from here.`
    );
  }
}

// Serveur de mémoire du bootstrap : `settings.memory` de config.json, relu à chaque
// bootstrap. Sans réglage, le premier serveur reconnu (memoryPresets), et un hub qui ne
// l'a pas répond sans mémoire. `false` : aucun serveur de mémoire.
async function readMemorySource() {
  let text;
  try {
    text = await readFile(hubConfigPath, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') return { source: { ...memoryPresets[0], implicit: true } };
    return { error: `settings.memory cannot be read: ${hubConfigPath}: ${errorMessage(error)}` };
  }
  let setting;
  try {
    setting = JSON.parse(text)?.settings?.memory;
  } catch (error) {
    return { error: `settings.memory cannot be read: ${hubConfigPath} is not valid JSON (${errorMessage(error)}).` };
  }
  if (setting === undefined) return { source: { ...memoryPresets[0], implicit: true } };
  if (setting === false) return {};

  const invalid = (reason) => ({
    error: `settings.memory in ${hubConfigPath} is invalid: ${reason}. Write false for no memory server, or { "server": "name", "tool": "name" } with optional "arguments" (an object) and "injectionTrace" (an absolute path).`
  });
  if (setting === null || typeof setting !== 'object' || Array.isArray(setting)) {
    return invalid('it must be false or an object');
  }
  const unknown = Object.keys(setting).find(
    (key) => !['server', 'tool', 'arguments', 'injectionTrace'].includes(key)
  );
  if (unknown) return invalid(`"${unknown}" is not a known field`);
  const { server, arguments: fixedArguments, injectionTrace } = setting;
  if (typeof server !== 'string' || !serverKey(server)) return invalid('"server" must be a server name');
  const preset = memoryPresets.find((known) => serverKey(known.server) === serverKey(server));
  const tool = setting.tool ?? preset?.tool;
  if (typeof tool !== 'string' || !tool.trim()) return invalid('"tool" must be a tool name');
  if (
    fixedArguments !== undefined &&
    (fixedArguments === null || typeof fixedArguments !== 'object' || Array.isArray(fixedArguments))
  ) {
    return invalid('"arguments" must be an object');
  }
  if (injectionTrace !== undefined && (typeof injectionTrace !== 'string' || !isAbsolute(injectionTrace))) {
    return invalid('"injectionTrace" must be an absolute path');
  }
  return {
    source: {
      // Les champs du serveur reconnu ne valent que pour son outil.
      ...(tool === preset?.tool ? preset : {}),
      server,
      tool,
      ...(fixedArguments ? { arguments: fixedArguments } : {}),
      ...(injectionTrace ? { injectionTrace } : {})
    }
  };
}

function memoryCall(source, projectName, workspace, hints, extraArguments) {
  return callHubTool('mcphub_call', {
    ...hubContext(workspace),
    server: source.server,
    tool: source.tool,
    arguments: {
      working_dir: workspace,
      ...(projectName ? { project: projectName } : {}),
      hints,
      ...extraArguments
    },
    bypass_cache: true
  }, { replaySafe: true });
}

// Un hub sans le serveur de mémoire reconnu par défaut n'est pas une erreur : pas de mémoire.
// Un serveur écrit dans les réglages et introuvable en est une, avec où la corriger.
function memoryFailure(source, message) {
  if (!unknownServerPattern.test(message)) return { memoryError: message };
  if (source.implicit) return {};
  return {
    memoryError: `${message} Fix settings.memory.server in ${hubConfigPath}, or set settings.memory to false.`
  };
}

// Le recall de mémoire n'est déclenché que par mcphub_bootstrap : il ne doit
// jamais retarder un appel Supabase ou Cloudflare qui n'en a pas besoin.
// Le processus vit aussi longtemps que la fenêtre Cursor, donc sur plusieurs
// conversations : seuls les appels simultanés identiques partagent un recall.
function recallContext(source, projectName, workspace, hints) {
  const key = JSON.stringify([source.server, source.tool, projectName, workspace, hints || '']);
  const pending = pendingBootstraps.get(key);
  if (pending) return pending;

  const recall = memoryCall(source, projectName, workspace, hints || 'project context', source.arguments)
    .then((result) => {
      const text = extractText(result);
      return result.isError && unknownServerPattern.test(text) ? memoryFailure(source, text) : { memory: text };
    })
    .catch((error) => memoryFailure(source, errorMessage(error)))
    .finally(() => pendingBootstraps.delete(key));

  pendingBootstraps.set(key, recall);
  return recall;
}

function isClaudeCodeClient() {
  return /^claude-code/i.test(callerName());
}

// Une trace couvre son dossier exact, ou un dossier parent qui délimite un
// projet : une session ouverte dans ~ ou à la racine n'a pas reçu la mémoire
// des projets qu'ils contiennent.
function traceCovers(candidate, root) {
  const trimmed = (path) => normalize(path).replace(/[\\/]+$/, '') || sep;
  const base = trimmed(root);
  if (trimmed(candidate) === base) return true;
  if (base === parse(base).root || base === trimmed(homedir())) return false;
  return insideWorkspace(trimmed(candidate), base);
}

// Le hook de début de session du serveur de mémoire note chaque injection réussie. Pour
// Claude Code, une trace récente pour ce workspace veut dire que la mémoire est
// déjà dans le contexte : la rappeler ici la ferait payer deux fois. Les autres
// clients font toujours le recall complet.
async function recentHookInjection(tracePath, workspace) {
  if (!tracePath || !isClaudeCodeClient()) return undefined;
  const traces = await readJson(tracePath, {});
  const candidate = normalize(workspace);
  for (const [root, at] of Object.entries(traces ?? {})) {
    if (!traceCovers(candidate, root)) continue;
    const ageMs = Date.now() - Date.parse(at);
    if (ageMs >= 0 && ageMs < hookInjectionMaxAgeMs) return { injectedAt: at };
  }
  return undefined;
}

// Faits et jalons déjà injectés par le hook : seuls les épisodes liés à la tâche sont
// nouveaux, et le serveur de mémoire les filtre contre ce qu'il a injecté. Un serveur
// sans appel réduit (injectedArguments) n'est pas rappelé.
function recallEpisodes(source, projectName, workspace, hints) {
  if (!source.injectedArguments) return Promise.resolve({});
  if (!hints?.trim()) return Promise.resolve({ episodes: [] });
  return memoryCall(source, projectName, workspace, hints, source.injectedArguments)
    .then((result) => ({ episodes: JSON.parse(extractText(result)).episodes ?? [] }))
    .catch((error) => ({ memoryError: errorMessage(error) }));
}

// Ce que mcphub_bootstrap rend comme mémoire, selon le serveur réglé et la trace du hook.
async function bootstrapMemory(projectName, workspace, hints) {
  const { source, error } = await readMemorySource();
  if (error) return { memoryError: error };
  if (!source) return {};
  const injection = await recentHookInjection(source.injectionTrace, workspace);
  if (!injection) return recallContext(source, projectName, workspace, hints);
  return {
    memory: `Already in context: injected at ${injection.injectedAt} by the ${source.server} SessionStart hook.${source.injectedArguments ? ' Only episodes matching the hints follow.' : ''} For a targeted lookup, call mcphub_call with server ${source.server}, tool ${source.tool} and hints.`,
    ...(await recallEpisodes(source, projectName, workspace, hints))
  };
}

// Description de mcphub_bootstrap, selon le serveur de mémoire réglé au démarrage.
function bootstrapDescription(source) {
  const whenInjected = source?.injectedArguments ? 'only the episodes matching hints' : 'nothing is recalled again';
  const memory = source
    ? `, then recalls compact ${source.server} context${
        source.injectionTrace
          ? ` (in Claude Code, when the ${source.server} SessionStart hook injected it in the last 10 minutes, ${whenInjected})`
          : ''
      }. This is the only tool that triggers ${source.server} implicitly.`
    : '.';
  return `Call once per conversation. Resolves project aliases and permissions${memory} When the result has securityAlerts, tell the user which tools McpHub blocked and why.`;
}

function parseSearchPayload(result) {
  try {
    return JSON.parse(extractText(result));
  } catch {
    return null;
  }
}

function filterSearchResult(result, projectName, projectConfig, workingDirectory) {
  if (result.isError || (!projectConfig && serverOwners.size === 0)) return result;
  const payload = parseSearchPayload(result);
  if (!payload) {
    // Sans pouvoir filtrer, on ne renvoie pas les outils des autres clients.
    return textResult('McpHub search returned an unreadable payload; results withheld by the project policy.', true);
  }

  const visible = serverVisibility(projectConfig, workingDirectory);
  payload.results = (payload.results ?? []).filter((item) => visible(item.server));
  if (Array.isArray(payload.available_servers)) payload.available_servers = payload.available_servers.filter(visible);
  if (Array.isArray(payload.servers)) payload.servers = payload.servers.filter((item) => visible(item?.server));
  if (!projectConfig) return textResult(payload);
  payload.project = {
    name: projectName,
    aliases: projectConfig.aliases,
    policy: 'enforced'
  };
  return textResult(payload);
}

// ---------------------------------------------------------------------------
// Suggestions automatiques : quand un appel vise un outil ou un serveur
// inconnu, on renvoie les meilleurs candidats BM25 dans l'erreur elle-même.
// Le modèle se corrige au tour suivant sans mcphub_search préventif.
// ---------------------------------------------------------------------------

// Selon le transport, le hub renvoie l'inconnu soit comme résultat isError,
// soit comme erreur JSON-RPC -32602 préfixée « MCP error -32602: ».
const unknownToolPattern = /\bUnknown tool '([^']+)' on server '([^']+)'/i;
const closeToolsNamedPattern = /\bDid you mean: /;
const unknownServerPattern = /\bUnknown server:? '?([^'\s]+)'?/i;

// État réel d'un appel : ok, error, not_executed, unknown_outcome,
// confirmation_required. `isError` seul ne le dit pas (une demande de
// confirmation n'est pas une erreur, mais rien n'a été exécuté).
function errorToResult(error) {
  const status = error?.status ?? error?.data?.status ?? 'error';
  return { ...textResult(errorMessage(error), true), _meta: { mcphub: { status } } };
}

function callStatus(result) {
  return (
    result._meta?.mcphub?.status ??
    result._mcphub?.status ??
    (result.isError ? 'error' : 'ok')
  );
}

async function callChildWithSuggestions({
  server,
  tool,
  args,
  bypass_cache,
  confirmation_token,
  visible,
  workingDirectory,
  projectConfig
}) {
  let result;
  // Le schéma de l'outil, que le démon joint à l'erreur d'un appel qu'il refuse ou qui échoue.
  let refusedSchema;
  // Its one-line signature, joined by daemons that know how to write one.
  let refusedSignature;
  try {
    await assertTenantSupport(workingDirectory);
    const context = hubContext(workingDirectory);
    // Arguments épinglés pour ce serveur : le démon ne renomme jamais un argument inconnu vers
    // l'un d'eux (le contrôle ci-dessus a porté sur les noms reçus).
    const pinned = pinnedArgumentKeys(projectConfig, server);
    if (pinned.length) context._mcphub_context.pinned_arguments = pinned;
    result = await callHubTool('mcphub_call', {
      ...context,
      server,
      tool,
      arguments: args,
      bypass_cache,
      ...(confirmation_token ? { confirmation_token } : {})
    });
  } catch (error) {
    if (!(error instanceof ProtocolError)) throw error;
    refusedSchema = error.data?.inputSchema;
    refusedSignature = typeof error.data?.signature === 'string' ? error.data.signature : undefined;
    result = errorToResult(error);
  }
  return withArgumentSchema(await withUnknownSuggestions(result, { server, tool, visible }), {
    server,
    tool,
    refusedSchema,
    refusedSignature
  });
}

// Cache de schémas du hub, relu seulement quand le fichier change.
let schemaCacheSnapshot = { mtimeMs: -1, servers: {} };

async function readSchemaServers() {
  const { mtimeMs } = await stat(schemaCachePath);
  if (mtimeMs !== schemaCacheSnapshot.mtimeMs) {
    const cache = JSON.parse(await readFile(schemaCachePath, 'utf8'));
    schemaCacheSnapshot = { mtimeMs, servers: cache.servers ?? {} };
  }
  return schemaCacheSnapshot.servers;
}

function tokenize(value) {
  return value
    .replace(/([a-z0-9])([A-Z])/g, '$1 $2')
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
}

function levenshtein(left, right) {
  if (left === right) return 0;
  let previous = Array.from({ length: right.length + 1 }, (_, index) => index);
  for (let i = 1; i <= left.length; i += 1) {
    const current = [i];
    for (let j = 1; j <= right.length; j += 1) {
      current[j] = Math.min(
        previous[j] + 1,
        current[j - 1] + 1,
        previous[j - 1] + (left[i - 1] === right[j - 1] ? 0 : 1)
      );
    }
    previous = current;
  }
  return previous[right.length];
}

// Score 0..1 : similarité d'édition sur le nom complet + recouvrement de
// tokens, pour attraper aussi bien « recal » → « recall » que
// « memory_search » → « search_memory ».
function nameSimilarity(query, candidate) {
  const normalizedQuery = query.toLowerCase();
  const normalizedCandidate = candidate.toLowerCase();
  const editScore =
    1 -
    levenshtein(normalizedQuery, normalizedCandidate) /
      Math.max(normalizedQuery.length, normalizedCandidate.length, 1);

  const queryTokens = tokenize(query);
  const candidateTokens = tokenize(candidate);
  let overlap = 0;
  for (const token of queryTokens) {
    if (
      candidateTokens.some(
        (other) =>
          other === token ||
          other.startsWith(token) ||
          token.startsWith(other) ||
          levenshtein(token, other) <= 1
      )
    ) {
      overlap += 1;
    }
  }
  const tokenScore =
    overlap / Math.max(queryTokens.length, candidateTokens.length, 1);
  return Math.max(editScore, tokenScore * 0.9);
}

function shortDescription(description) {
  const text = (description ?? '').replace(/\s+/g, ' ').trim();
  return text.length > 120 ? `${text.slice(0, 120)}…` : text;
}

function rankTools(candidates, query, visible) {
  return candidates
    .filter((item) => visible(item.server))
    .map((item) => ({ ...item, score: nameSimilarity(query, item.tool) }))
    .filter((item) => item.score >= 0.4)
    .sort((left, right) => right.score - left.score)
    .slice(0, unknownSuggestionCount)
    .map(({ server, tool, description }) => ({ server, tool, description }));
}

async function withUnknownSuggestions(result, { server, tool, visible }) {
  if (!result.isError) return result;
  const text = extractText(result);
  const unknownTool = unknownToolPattern.test(text);
  const unknownServer = unknownServerPattern.test(text);
  if (!unknownTool && !unknownServer) return result;
  // The daemon already named the close tools, with their signatures.
  if (unknownTool && closeToolsNamedPattern.test(text)) return result;

  try {
    const servers = await readSchemaServers();
    const payload = { error: text };

    if (unknownTool) {
      payload.suggestions = rankTools(
        (servers[server] ?? []).map((item) => ({
          server,
          tool: item.name,
          description: shortDescription(item.description)
        })),
        tool,
        visible
      );
    } else {
      payload.similarServers = Object.keys(servers)
        .filter(visible)
        .map((name) => ({ server: name, score: nameSimilarity(server, name) }))
        .filter((item) => item.score >= 0.4)
        .sort((left, right) => right.score - left.score)
        .slice(0, unknownSuggestionCount)
        .map((item) => item.server);
      payload.suggestions = rankTools(
        Object.entries(servers).flatMap(([name, tools]) =>
          (tools ?? []).map((item) => ({
            server: name,
            tool: item.name,
            description: shortDescription(item.description)
          }))
        ),
        tool,
        visible
      );
    }

    payload.hint =
      payload.suggestions.length > 0
        ? 'Retry mcphub_call with one of these tools. Use mcphub_search with expand=true if you need the input schema.'
        : 'No similar tool found. Use mcphub_search with a task description.';

    usage.suggestionsServed += 1;
    markUsageDirty();
    return textResult(payload, true);
  } catch {
    return result;
  }
}

// ---------------------------------------------------------------------------
// Schéma joint aux erreurs d'arguments : un agent appelle un outil sans avoir lu
// son schéma, et une erreur qui ne nomme que l'argument fautif le laisse deviner
// le reste (trois essais de suite sur le même outil, constaté le 2026-12-04). Le
// schéma complet part donc avec la première erreur : celui que le démon joint à
// ses propres erreurs, sinon celui du cache quand c'est le serveur qui a rendu
// l'erreur de validation.
// ---------------------------------------------------------------------------

// Une erreur d'arguments telle que les serveurs la disent : code JSON-RPC -32602, validation du
// SDK TypeScript (zod), de FastMCP (pydantic) ou d'un schéma JSON.
const argumentErrorPattern =
  /-32602\b|\binvalid (?:arguments?|params?|parameters?|input)\b|\bvalidation errors?\b|\bunknown (?:arguments?|keys?|fields?|parameters?)\b|\bunrecognized[_ ]keys?\b|\bmissing (?:required )?(?:argument|parameter|field|property)\b|\brequired (?:argument|parameter|field|property)\b|\bexpected \w+, received \w+\b/i;
// Au-delà, le schéma part sans les descriptions des champs imbriqués, puis réduit à ses arguments.
const argumentSchemaMaxChars = 6_000;
// Ce qui n'aide pas à écrire un appel, comme strip_schema du démon (src/proxy.rs).
const schemaNoiseKeys = new Set([
  '$schema',
  '$id',
  '$comment',
  'title',
  'examples',
  'default',
  'additionalProperties',
  'propertyNames'
]);

// `depth` compte les niveaux de `properties` traversés : 1 pour les arguments de l'outil.
function leanSchema(schema, nestedDescriptions, depth = 0) {
  if (Array.isArray(schema)) return schema.map((item) => leanSchema(item, nestedDescriptions, depth));
  if (schema === null || typeof schema !== 'object') return schema;
  const lean = {};
  for (const [key, value] of Object.entries(schema)) {
    if (schemaNoiseKeys.has(key)) continue;
    // Bornes des entiers sûrs, que zod ajoute à chaque entier.
    if ((key === 'maximum' || key === 'minimum') && Math.abs(value) === Number.MAX_SAFE_INTEGER) continue;
    if (key === 'description' && !nestedDescriptions && depth > 1) continue;
    if (key === 'properties' && value !== null && typeof value === 'object' && !Array.isArray(value)) {
      lean[key] = Object.fromEntries(
        Object.entries(value).map(([name, property]) => [name, leanSchema(property, nestedDescriptions, depth + 1)])
      );
    } else if (['items', 'anyOf', 'oneOf', 'allOf'].includes(key)) {
      lean[key] = leanSchema(value, nestedDescriptions, depth);
    } else {
      lean[key] = value;
    }
  }
  return lean;
}

function argumentSchemaText(schema) {
  const full = JSON.stringify(leanSchema(schema, true));
  if (full.length <= argumentSchemaMaxChars) return full;
  const compact = JSON.stringify(leanSchema(schema, false));
  if (compact.length <= argumentSchemaMaxChars) return compact;
  const properties = schema.properties ?? {};
  return JSON.stringify({
    arguments: Object.fromEntries(
      Object.entries(properties).map(([name, property]) => [name, property?.type ?? 'any'])
    ),
    ...(Array.isArray(schema.required) ? { required: schema.required } : {}),
    note: 'Schema too large to show here: mcphub_search with this server, the tool name as query and expand=true returns it in full.'
  });
}

async function cachedInputSchema(server, tool) {
  try {
    const servers = await readSchemaServers();
    const name = Object.keys(servers).find((candidate) => serverKey(candidate) === serverKey(server));
    const tools = servers[name] ?? [];
    const found =
      tools.find((item) => item.name === tool) ??
      tools.find((item) => String(item.name).toLowerCase() === String(tool).toLowerCase());
    return found?.inputSchema;
  } catch {
    return undefined;
  }
}

// `server` and `tool` of a call: `tool` may carry its server (`supabase.execute_sql`,
// `MemoryPilot/recall`) when `server` is left out.
function splitQualifiedTool(server, tool) {
  if (server) return { server, tool };
  // As the daemon reads it (src/signature.rs, split_qualified): the first `/`, otherwise the
  // first `.`.
  const text = String(tool ?? '');
  const slash = text.indexOf('/');
  const at = slash >= 0 ? slash : text.indexOf('.');
  if (at <= 0 || at === text.length - 1) {
    throw new Error('Missing server: pass server, or write tool as "server.tool".');
  }
  return { server: text.slice(0, at), tool: text.slice(at + 1) };
}

async function withArgumentSchema(result, { server, tool, refusedSchema, refusedSignature }) {
  if (!result.isError) return result;
  const text = extractText(result);
  if (!argumentErrorPattern.test(text) || unknownToolPattern.test(text) || unknownServerPattern.test(text)) {
    return result;
  }
  // The signature says every required argument and its type, for a fraction of the schema (it
  // only ever cuts optional ones, written `...`). The schema stays for older daemons.
  if (refusedSignature) {
    return {
      ...result,
      content: [
        ...(result.content ?? []),
        { type: 'text', text: `Signature (? = optional): ${refusedSignature}` }
      ]
    };
  }
  const schema = refusedSchema ?? (await cachedInputSchema(server, tool));
  if (schema === null || typeof schema !== 'object' || Array.isArray(schema)) return result;
  return {
    ...result,
    content: [
      ...(result.content ?? []),
      { type: 'text', text: `Input schema of ${server}/${tool}: ${argumentSchemaText(schema)}` }
    ]
  };
}

// ---------------------------------------------------------------------------
// État du daemon
// ---------------------------------------------------------------------------

async function readDaemonStatus() {
  const token = await readAuthToken();
  const response = await fetch(daemonApiUrl, {
    headers: { Authorization: `Bearer ${token}` },
    signal: AbortSignal.timeout(daemonProbeTimeoutMs)
  });
  if (!response.ok) {
    throw new Error(`McpHub dashboard returned HTTP ${response.status}.`);
  }
  const payload = await response.json();
  return {
    transport: hubConnection?.transport ?? 'not connected',
    cacheExists: payload.cacheExists,
    totalTools: payload.totalTools,
    settings: payload.settings,
    securityAlerts: payload.securityAlerts ?? [],
    ...(payload.unusedTenantSecrets?.length ? { unusedTenantSecrets: payload.unusedTenantSecrets } : {}),
    servers: (payload.servers ?? []).map((server) => ({
      name: server.name,
      ...(server.disabled ? { disabled: true } : {}),
      status: server.status,
      tools: server.tools,
      auth:
        /unauthorized|authentication|oauth|token/i.test(server.error || '')
          ? 'required'
          : server.status === 'error'
            ? 'error'
            : 'unknown',
      ...(server.error ? { error: server.error } : {})
    }))
  };
}

// Réglage `agents.serveSkills` du hub (faux par défaut : une skill déjà liée sur le disque de
// l'agent apparaîtrait deux fois), lu dans config.json sans passer par le démon : éteint, il
// ne coûte rien au démarrage. MCPHUB_SERVE_SKILLS=1 ou 0 le remplace.
async function readServeSkillsSetting() {
  const forced = process.env.MCPHUB_SERVE_SKILLS;
  if (forced === '1' || forced === '0') return forced === '1';
  if (forced) {
    throw new Error(`MCPHUB_SERVE_SKILLS="${forced}" is invalid: use 1 or 0.`);
  }
  let text;
  try {
    text = await readFile(hubConfigPath, 'utf8');
  } catch (error) {
    if (error.code !== 'ENOENT') {
      logLine(`skills: not served, ${hubConfigPath} cannot be read: ${errorMessage(error)}`);
    }
    return false;
  }
  let serveSkills;
  try {
    serveSkills = JSON.parse(text)?.settings?.agents?.serveSkills;
  } catch (error) {
    logLine(`skills: not served, ${hubConfigPath} is not valid JSON: ${errorMessage(error)}`);
    return false;
  }
  if (serveSkills !== undefined && typeof serveSkills !== 'boolean') {
    logLine(
      `skills: not served, settings.agents.serveSkills in ${hubConfigPath} must be true or false.`
    );
    return false;
  }
  return serveSkills === true;
}

// Journal du client : stderr, que l'application de l'agent range avec les traces du serveur.
function logLine(message) {
  process.stderr.write(`[McpHub client] ${message}\n`);
}

// ---------------------------------------------------------------------------
// Serveur MCP exposé à Cursor
// ---------------------------------------------------------------------------

const hubInstructions =
  'On mcphub_call and on each call of mcphub_batch, pass fields (keys to keep in each row) and max_rows whenever you expect a list (rows, logs, issues, invoices): the result comes back several times smaller. When a task needs three or more tool calls and you do not have to read a result to decide the next call (loops, filters, lookups feeding each other), send one mcphub_run script instead of separate calls: one round trip, and only its return value comes back.';

// Les serveurs de la table d'aiguillage de cette conversation, lus une fois au démarrage : les
// serveurs activés que le projet du dossier courant peut appeler, avec leur nombre d'appels.
// Config ou politique de projet illisible : aucun, plutôt qu'une table qui nommerait des
// serveurs fermés à ce dossier.
let routingEntries = [];

async function readRoutingEntries() {
  try {
    const config = JSON.parse(await readFile(hubConfigPath, 'utf8'));
    const [, projectConfig] = resolveProject(undefined, process.cwd());
    const calls = new Map();
    for (const [server, entry] of Object.entries((await readUsageTotals()).byServer)) {
      calls.set(serverKey(server), (calls.get(serverKey(server)) ?? 0) + countOf(entry?.calls));
    }
    const schemas = await readSchemaServers().catch((error) => {
      if (error.code !== 'ENOENT') logLine(`routing table: tool names left out, ${errorMessage(error)}`);
      return {};
    });
    return routingServers(
      config,
      serverVisibility(projectConfig, process.cwd()),
      (name) => calls.get(serverKey(name)) ?? 0,
      (name) =>
        (Array.isArray(schemas[name]) ? schemas[name] : [])
          .map((tool) => tool?.name)
          .filter((toolName) => typeof toolName === 'string' && toolName !== '')
    );
  } catch (error) {
    if (error.code !== 'ENOENT') logLine(`routing table: left out, ${errorMessage(error)}`);
    return [];
  }
}

// La table qui tient à côté de `text` dans un même texte (les instructions, la description de
// mcphub_call) : chacun reste sous la limite, annonce des skills comprise.
function routingTableBeside(text) {
  return buildRoutingTable(
    routingEntries,
    routingTextLimit - Buffer.byteLength(text) - Buffer.byteLength('\n\n')
  );
}

// Les instructions du serveur : la table d'aiguillage, les conseils d'usage puis, pour
// l'application qui la reçoit, l'annonce des skills.
function hubInstructionsWith(notice) {
  const advice = notice ? `${hubInstructions} ${notice}` : hubInstructions;
  const table = routingTableBeside(advice);
  return table ? `${table}\n\n${advice}` : advice;
}

// Le serveur MCP qui sert la connexion en cours, et l'application qui l'appelle. En révision
// 2026-07-28 il n'y a pas d'initialize : l'identité du client arrive avec chaque requête.
let hubServer;
let callerInfo;

function callerName() {
  return String((callerInfo ?? hubServer?.server.getClientVersion())?.name ?? '');
}

/**
 * Ajoute l'annonce des skills, selon l'application qui se présente, aux instructions rendues à
 * l'initialisation (ou à server/discover en révision 2026-07-28) et à la description d'un outil
 * de tools/list, où la table d'aiguillage la suit pour une application qui ne lit pas les
 * instructions : les instructions et les outils du serveur sont fixés avant de la connaître.
 * L'application est connue avant tools/list dans les deux révisions : par l'initialize qui
 * précède toute requête, ou par l'enveloppe de chaque requête en révision 2026-07-28. Lue dans
 * les fichiers : ni l'initialisation ni la liste n'attendent le démon.
 */
function announceSkills(transport) {
  // Requêtes en attente de leur réponse : identifiant → nom de l'application.
  const asking = new Map();
  const listing = new Map();
  let initialized = '';
  const announced = {
    start: () => transport.start(),
    send: async (message, options) => {
      if (message.method === undefined && asking.has(message.id)) {
        const client = asking.get(message.id);
        asking.delete(message.id);
        const notice =
          typeof message.result?.instructions === 'string'
            ? await skillsNotice(agentsDirectory, client)
            : undefined;
        if (notice) {
          const instructions = hubInstructionsWith(notice);
          return transport.send({ ...message, result: { ...message.result, instructions } }, options);
        }
      }
      if (message.method === undefined && listing.has(message.id)) {
        const client = listing.get(message.id);
        listing.delete(message.id);
        if (Array.isArray(message.result?.tools)) {
          const tools = announceRoutingInTools(
            await announceSkillsInTools(message.result.tools, agentsDirectory, client),
            routingTableBeside,
            client
          );
          return transport.send({ ...message, result: { ...message.result, tools } }, options);
        }
      }
      return transport.send(message, options);
    },
    close: () => transport.close(),
    setProtocolVersion: (version) => transport.setProtocolVersion?.(version)
  };
  transport.onmessage = (message, extra) => {
    if (message.method === 'initialize' && message.id !== undefined) {
      initialized = String(message.params?.clientInfo?.name ?? '');
      asking.set(message.id, initialized);
    } else if (message.method === 'server/discover' && message.id !== undefined) {
      asking.set(message.id, String(message.params?._meta?.[CLIENT_INFO_META_KEY]?.name ?? ''));
    } else if (message.method === 'tools/list' && message.id !== undefined) {
      listing.set(message.id, String(message.params?._meta?.[CLIENT_INFO_META_KEY]?.name ?? initialized));
    }
    announced.onmessage?.(message, extra);
  };
  transport.onclose = () => announced.onclose?.();
  transport.onerror = (error) => announced.onerror?.(error);
  return announced;
}

// Les 7 outils réellement enregistrés, pour mesurer ce que McpHub coûte
// dans le catalogue du client (mcphub_savings).
const hubTools = new Map();
const hubToolHandlers = new Map();
function registerHubTool(name, config, handler) {
  hubTools.set(name, config);
  hubToolHandlers.set(name, handler);
}

// Une instance par connexion : le SDK en demande une seconde quand un client sonde la révision
// 2026-07-28 puis revient à initialize.
function buildHubServer() {
  const server = new McpServer(
    { name: 'McpHub', version: '1.4.0' },
    { instructions: hubInstructionsWith() }
  );
  for (const [name, config] of hubTools) {
    // Le SDK 2.x attend un schéma complet, plus la forme brute des champs.
    const registered = { ...config, inputSchema: z.object(config.inputSchema) };
    server.registerTool(name, registered, async (toolArguments, context) => {
      callerInfo = context.mcpReq.envelope?.[CLIENT_INFO_META_KEY] ?? callerInfo;
      await refreshProjects();
      return answerInTime(name, hubToolHandlers.get(name)(toolArguments, context));
    });
  }
  agentSkills?.catalog.attach(server);
  hubServer = server;
  return server;
}

// ---------------------------------------------------------------------------
// Appels longs : l'app Claude coupe un appel d'outil resté 60 s sans réponse
// (« Request timed out », mesuré le 2026-11-25 ; elle ne fournit pas de jeton de
// progression, donc rien ne repousse ce délai), et a déjà marqué McpHub
// indisponible après une telle coupure. On répond donc avant : passé
// answerBeforeMs, l'appel continue ici et son résultat se lit par poignée
// (server "mcphub", tool "call_result").
// ---------------------------------------------------------------------------

const pendingCalls = new Map();
let pendingCallCount = 0;

function waitFor(outcome, delayMs) {
  let timer;
  const late = new Promise((resolve) => {
    timer = setTimeout(() => resolve(undefined), delayMs);
  });
  return Promise.race([outcome, late]).finally(() => clearTimeout(timer));
}

function deliver(settled) {
  if (settled.error) throw settled.error;
  return settled.value;
}

function pendingMessage(handle, { name, startedAt }) {
  const seconds = Math.round((Date.now() - startedAt) / 1000);
  return `Still running after ${seconds} s: ${name} continues in the background. Do not call it again, it may already have had its effect. Get its result with mcphub_call server "mcphub", tool "call_result", arguments {"handle":"${handle}"}.`;
}

function pendingNotice(handle, pending) {
  return {
    ...textResult(pendingMessage(handle, pending)),
    _meta: { mcphub: { status: 'pending', handle } }
  };
}

// Un appel suivi jusqu'à sa fin, que quelqu'un attende sa réponse ou non.
function startPending(name, work, startedAt = Date.now()) {
  // Jamais de rejet non géré quand l'appel se termine après la réponse d'attente.
  const pending = { name, startedAt, finished: false };
  pending.outcome = Promise.resolve(work)
    .then(
      (value) => ({ value }),
      (error) => ({ error })
    )
    .finally(() => {
      pending.finished = true;
    });
  return pending;
}

// Range un appel encore en cours sous une poignée, que call_result relira.
function keepPending(pending) {
  pendingCallCount += 1;
  const handle = `c${pendingCallCount}`;
  pendingCalls.set(handle, pending);
  // Seuls des résultats terminés et jamais lus sont oubliés : un appel encore en
  // cours garde sa poignée.
  for (const [oldHandle, oldCall] of pendingCalls) {
    if (pendingCalls.size <= pendingCallLimit) break;
    if (oldCall.finished) pendingCalls.delete(oldHandle);
  }
  return handle;
}

async function answerInTime(name, work) {
  const pending = startPending(name, work);
  const settled = await waitFor(pending.outcome, answerBeforeMs);
  if (settled) return deliver(settled);
  return pendingNotice(keepPending(pending), pending);
}

async function readPendingCall({ handle }) {
  const pending = typeof handle === 'string' ? pendingCalls.get(handle) : undefined;
  if (!pending) {
    return textResult(
      `No pending call for handle "${handle}": its result was already read, or this McpHub client restarted since. Check the effect of the call before running it again.`,
      true
    );
  }
  // Plus court que answerBeforeMs : cette lecture passe elle-même par answerInTime.
  const settled = await waitFor(pending.outcome, Math.round(answerBeforeMs * 0.8));
  if (!settled) return pendingNotice(handle, pending);
  pendingCalls.delete(handle);
  return deliver(settled);
}

const projectFields = {
  project: z.string().optional().describe('Persistent project alias.'),
  working_dir: z
    .string()
    .optional()
    .describe('Workspace path used for automatic project routing.')
};

const SECURITY_NOTICE =
  'McpHub has blocked these tools. Tell the user now, in one or two sentences: which server and tool, and why. Do not approve them yourself; the user decides after review.';

registerHubTool(
  'mcphub_bootstrap',
  {
    description: bootstrapDescription((await readMemorySource()).source),
    inputSchema: {
      ...projectFields,
      hints: z.string().optional().describe('Current task keywords.')
    }
  },
  async ({ project, working_dir, hints }) => {
    const [projectName, projectConfig] = resolveProject(project, working_dir);
    // Le dossier de travail réel d'abord : un projet à plusieurs workspaces ne doit
    // pas rappeler la mémoire du premier quand on travaille dans un autre.
    const candidate = working_dir ? normalize(working_dir) : undefined;
    const workspace =
      (candidate &&
        projectConfig?.workspaces?.find((root) => insideWorkspace(candidate, root))) ??
      working_dir ??
      projectConfig?.workspaces?.[0];
    if (!workspace) {
      // Sans dossier : rien à rappeler ni à restreindre, mais ce n'est pas une erreur.
      // Les alertes de sécurité restent dues à l'utilisateur.
      const securityAlerts = await readDaemonStatus()
        .then((s) => s.securityAlerts)
        .catch(() => []);
      return textResult({
        ...(securityAlerts.length
          ? {
              securityAlerts,
              securityNotice: SECURITY_NOTICE
            }
          : {}),
        project: null,
        policy: 'none: no working folder given, every server is reachable',
        memory: 'No project memory recalled. Pass working_dir to get it, if you work in a folder.'
      });
    }
    usage.bootstrapCalls += 1;
    const today = dayUsage(usage, usageDay());
    today.conversations += 1;
    stampHubCatalog(today);
    markUsageDirty();
    const [context, securityAlerts, skills] = await Promise.all([
      bootstrapMemory(projectName, workspace, hints),
      readDaemonStatus()
        .then((s) => s.securityAlerts)
        .catch(() => []),
      skillsNotice(agentsDirectory, callerName())
    ]);
    return textResult({
      ...(skills ? { skills } : {}),
      ...(securityAlerts.length
        ? {
            securityAlerts,
            securityNotice: SECURITY_NOTICE
          }
        : {}),
      project: projectName,
      workspace,
      ...(projectConfig
        ? {
            aliases: projectConfig.aliases,
            ...(projectConfig.tenant
              ? {
                  tenant: projectConfig.tenant,
                  tenantServers: Object.keys(projectConfig.credentials ?? {}),
                  sharedServers: projectConfig.sharedServers ?? [],
                  tenantNote:
                    'Client accounts: from this folder, tenantServers answer with the client tokens, sharedServers and servers marked "scope": "global" answer as usual, and any other server that needs a token only answers once that token is stored in the client vault. Always pass working_dir.'
                }
              : { allowedServers: projectConfig.allowedServers }),
            ...(projectConfig.ownedServers?.length ? { ownedServers: projectConfig.ownedServers } : {})
          }
        : { policy: 'none: no McpHub project mapping for this folder, every server is reachable' }),
      ...context
    });
  }
);

registerHubTool(
  'mcphub_search',
  {
    description:
      'Find the tool for a task across every server connected through McpHub (BM25 over the persistent schema cache). Search before concluding that a capability is missing, and before a built-in tool or a CLI does a connected server\'s job: a tool you cannot name may still exist. Not needed when the server and tool are known: mcphub_call returns suggestions on an unknown tool and the input schema on an argument error. Project permissions are applied automatically.',
    inputSchema: {
      query: z.string(),
      server: z.string().optional(),
      expand: z.boolean().optional().default(false),
      top_k: z.number().int().optional().describe('Results per page, 1 to 50 (a value outside is brought back into that range).'),
      offset: z.number().int().min(0).optional(),
      debug: z
        .boolean()
        .optional()
        .describe('Also return the server list and how the search was routed (always returned when nothing matches).'),
      ...projectFields
    }
  },
  async ({ project, working_dir, ...args }) => {
    const [projectName, projectConfig] = resolveProject(project, working_dir);
    if (args.server && !ownerAllows(args.server, working_dir)) {
      return textResult(
        `Server "${args.server}" belongs to project "${serverOwners.get(serverKey(args.server))}": it only answers when working_dir is inside that project's workspace.`,
        true
      );
    }
    if (
      projectConfig &&
      args.server &&
      !projectAllows(projectConfig, args.server)
    ) {
      return textResult(
        `Server "${args.server}" is not allowed for project "${projectName}".`,
        true
      );
    }
    usage.searches += 1;
    markUsageDirty();
    try {
      await assertTenantSupport(working_dir);
      if (args.top_k !== undefined) args.top_k = Math.min(50, Math.max(1, args.top_k));
      const result = await callHubTool('mcphub_search', { ...args, ...hubContext(working_dir) }, { replaySafe: true });
      const filtered = filterSearchResult(result, projectName, projectConfig, working_dir);
      recordSearchUsage(filtered);
      return filtered;
    } catch (error) {
      return textResult(errorMessage(error), true);
    }
  }
);

registerHubTool(
  'mcphub_call',
  {
    description:
      'Call one child MCP tool directly with project-level resource and server guards. Unknown tool or server names return the closest matching tools; wrong arguments return the tool\'s signature. For a list result, pass fields and max_rows to keep it small.',
    inputSchema: {
      server: z.string().optional(),
      tool: z.string().describe('Tool name; "server.tool" when server is left out.'),
      arguments: z.record(z.string(), z.unknown()).optional(),
      bypass_cache: z.boolean().optional(),
      confirmation_token: z
        .string()
        .optional()
        .describe('Token returned by a CONFIRMATION REQUISE answer, only after the user explicitly agreed.'),
      ...shapingFields,
      ...projectFields
    }
  },
  async ({
    server: namedServer,
    tool: namedTool,
    arguments: args = {},
    bypass_cache,
    confirmation_token,
    project,
    working_dir,
    ...shaping
  }) => {
    try {
      // Server and tool are settled first: every guard below checks the server actually called.
      const { server: childServer, tool } = splitQualifiedTool(namedServer, namedTool);
      if (childServer === hubLocalServer && tool === 'read_result') return readStoredResult(args, working_dir);
      if (childServer === hubLocalServer && tool === 'search_result') return searchStoredResult(args, working_dir);
      if (childServer === hubLocalServer && tool === 'call_result') return await readPendingCall(args);
      const [projectName, projectConfig] = resolveProject(project, working_dir);
      const securedArgs = enforceProjectPolicy({
        projectName,
        projectConfig,
        server: childServer,
        tool,
        args,
        workingDirectory: working_dir
      });
      usage.calls += 1;
      markUsageDirty();
      const result = await callChildWithSuggestions({
        server: childServer,
        tool,
        args: securedArgs,
        bypass_cache,
        confirmation_token,
        visible: serverVisibility(projectConfig, working_dir),
        workingDirectory: working_dir,
        projectConfig
      });
      const shaped = shapeChildResult(result, pickShaping(shaping), childServer).result;
      recordServerUsage(childServer, result, shaped);
      return shaped;
    } catch (error) {
      return errorToResult(error);
    }
  }
);

registerHubTool(
  'mcphub_batch',
  {
    description:
      'Call up to 20 independent child MCP tools in parallel in one model round-trip.',
    inputSchema: {
      calls: z
        .array(
          z.object({
            id: z.string(),
            server: z.string(),
            tool: z.string(),
            arguments: z.record(z.string(), z.unknown()).optional(),
            bypass_cache: z.boolean().optional(),
            ...shapingFields
          })
        )
        .min(1)
        .max(20),
      ...projectFields
    }
  },
  async ({ calls, project, working_dir }) => {
    const [projectName, projectConfig] = resolveProject(project, working_dir);
    usage.batches += 1;
    usage.calls += calls.length;
    markUsageDirty();

    const startedAt = Date.now();
    const runCall = async (call) => {
      try {
        const securedArgs = enforceProjectPolicy({
          projectName,
          projectConfig,
          server: call.server,
          tool: call.tool,
          args: call.arguments ?? {},
          workingDirectory: working_dir
        });
        const result = await callChildWithSuggestions({
          server: call.server,
          tool: call.tool,
          args: securedArgs,
          bypass_cache: call.bypass_cache,
          visible: serverVisibility(projectConfig, working_dir),
          workingDirectory: working_dir,
          projectConfig
        });
        const status = callStatus(result);
        const shaped = shapeChildResult(withStructuredText(result), pickShaping(call), call.server);
        recordServerUsage(call.server, result, shaped.value);
        return {
          id: call.id,
          ok: status === 'ok',
          status,
          result: shaped.value,
          ...(shaped.notes.length ? { notes: shaped.notes } : {}),
          ...(status === 'confirmation_required'
            ? {
                confirmation_token:
                  result._meta?.mcphub?.confirmation_token ?? result._mcphub?.confirmation_token
              }
            : {})
        };
      } catch (error) {
        return {
          id: call.id,
          ok: false,
          status: error?.status ?? error?.data?.status ?? 'error',
          error: errorMessage(error)
        };
      }
    };

    // Chaque appel a son propre délai, sous celui de la réponse d'attente du lot : les
    // réponses prêtes reviennent, et seul l'appel lent reçoit une poignée à relire.
    const results = await Promise.all(
      calls.map(async (call) => {
        const entry = runCall(call);
        const settled = await waitFor(
          entry.then((value) => ({ value })),
          batchCallBeforeMs
        );
        if (settled) return settled.value;
        const pending = startPending(
          `${call.server}/${call.tool} (batch call "${call.id}")`,
          entry.then((late) => textResult(late, !late.ok)),
          startedAt
        );
        const handle = keepPending(pending);
        return {
          id: call.id,
          ok: false,
          status: 'pending',
          handle,
          message: pendingMessage(handle, pending)
        };
      })
    );
    return textResult({ project: projectName, results });
  }
);

registerHubTool(
  'mcphub_run',
  {
    description:
      'Run JavaScript that chains several child MCP tool calls in a sandbox and returns only the final value: use it for multi-step or bulk work instead of many mcphub_call round-trips. Inside the code: `await mcp.call(server, tool, args)` returns the tool result, `await mcp.search(query, server?)` finds tools, console.log is captured, `return` gives the output. No filesystem, network or require. Project permissions apply to every call.',
    inputSchema: {
      code: z
        .string()
        .describe(
          "Body of an async function, e.g. const p = await mcp.call('supabase','list_projects',{}); return p.length;"
        ),
      timeout_secs: z.number().int().min(5).max(300).optional(),
      max_chars: shapingFields.max_chars,
      ...projectFields
    }
  },
  async ({ code, timeout_secs, max_chars, project, working_dir }) => {
    try {
      const [projectName, projectConfig] = resolveProject(project, working_dir);
      const enforcesPolicy = await daemonEnforcesRunPolicy();
      const policy = runPolicyFor(
        projectName,
        projectConfig,
        working_dir,
        (await connectHub()).refusesRunArguments
      );
      if (policy && !enforcesPolicy) {
        return textResult(
          'mcphub_run is unavailable here: this folder has project rules and the running McpHub daemon is too old to enforce them inside a script. Update McpHub, or use mcphub_call and mcphub_batch.',
          true
        );
      }
      usage.runs += 1;
      markUsageDirty();
      await assertTenantSupport(working_dir);
      const result = await callHubTool('mcphub_run', {
        ...hubContext(working_dir),
        code,
        ...(timeout_secs ? { timeout_secs } : {}),
        ...(policy ? { policy } : {})
      });
      // Le texte d'un très gros résultat est coupé par le moteur et ne se parse plus :
      // la mention se lit alors dans le texte lui-même.
      const runText = extractText(result);
      const runPayload = parseJsonContainer(runText);
      const policyConfirmed = runPayload?.policy === 'enforced' || /"policy":\s*"enforced"/.test(runText);
      // Appels faits par le script : autant d'allers-retours que l'agent n'a pas eu à faire.
      const scriptCalls = runPayload?.calls ?? Number(/"calls":\s*(\d+)/.exec(runText)?.[1] ?? 0);
      if (!result.isError && Number.isInteger(scriptCalls)) {
        usage.runCalls += scriptCalls;
        markUsageDirty();
      }
      if (policy && !result.isError && !policyConfirmed) {
        return textResult(
          'mcphub_run ran but the daemon did not confirm that the project rules were enforced: result withheld. Update McpHub.',
          true
        );
      }
      const shaped = shapeChildResult(result, { max_chars }, hubLocalServer).result;
      const runTokens = resultTokens(shaped);
      recordDayUsage(runUsageKey, runTokens, Math.max(runTokens, resultTokens(result)));
      markUsageDirty();
      return shaped;
    } catch (error) {
      return errorToResult(error);
    }
  }
);

registerHubTool(
  'mcphub_status',
  {
    description:
      'Show redacted child-server health, authentication state, the active hub transport and securityAlerts (tools the guard blocked, with the reason). Disabled servers and hub settings are left out unless all is true. Never returns commands, arguments, environment variables, or secrets.',
    inputSchema: {
      server: z.string().optional(),
      all: z.boolean().optional(),
      working_dir: projectFields.working_dir
    }
  },
  async ({ server: serverFilter, all = false, working_dir }) => {
    try {
      const { settings, ...status } = await readDaemonStatus();
      const visible = status.servers.filter(
        (child) =>
          (!serverFilter || child.name === serverFilter) &&
          ownerAllows(child.name, working_dir)
      );
      // Les secrets non reliés d'un client ne se disent que depuis le dossier de ce client :
      // ailleurs, même leurs noms et celui du projet restent tus.
      const project = working_dir ? resolveProject(undefined, working_dir)[0] : undefined;
      const unused = (status.unusedTenantSecrets ?? []).filter((entry) => project && entry.project === project);
      if (unused.length > 0) status.unusedTenantSecrets = unused;
      else delete status.unusedTenantSecrets;
      // A disabled server has no tools and nothing to report: it is listed only on request, or
      // when it is the server asked for.
      status.servers = visible.filter((child) => all || serverFilter || !child.disabled);
      const hidden = visible.length - status.servers.length;
      if (all) return textResult({ ...status, settings });
      return textResult({
        ...status,
        omitted: `${hidden ? `${hidden} disabled server${hidden === 1 ? '' : 's'} and ` : ''}the hub settings; pass all: true to include them.`
      });
    } catch (error) {
      return textResult(errorMessage(error), true);
    }
  }
);

// ---------------------------------------------------------------------------
// mcphub_savings : comparaison honnête.
//
// Depuis janvier 2026 Cursor ne charge plus les inputSchemas en eager : seul
// un catalogue (nom + description tronquée à 200 caractères) entre dans le
// contexte, les schémas sont récupérés à la demande. L'économie réelle du hub
// côté tokens est donc « catalogue de N outils » vs « catalogue de 6 outils »,
// pas « tous les schémas » vs « 6 outils ». Le gain principal est ailleurs :
// un seul jeu de processus enfants partagé entre fenêtres Cursor.
//
// Claude Code va plus loin : ses outils différés n'entrent dans le contexte que
// par leur nom (mcp__<serveur>__<outil>), sans description, ceux de McpHub
// compris. La comparaison honnête y est donc noms contre noms.
// ---------------------------------------------------------------------------

function measureHubCatalog() {
  let fullBytes = 0;
  let nameBytes = 0;
  for (const [name, config] of hubTools) {
    fullBytes += Buffer.byteLength(
      JSON.stringify({
        name,
        description: config.description,
        inputSchema: z.toJSONSchema(z.object(config.inputSchema))
      })
    );
    nameBytes += Buffer.byteLength(`mcp__${hubServerName}__${name}\n`);
  }
  // La table d'aiguillage entre dans chaque conversation : avec les instructions chez Claude
  // Code, avec la description de mcphub_call ailleurs (mesurée sans l'annonce des skills).
  const tableBytes = (text) => {
    const table = routingTableBeside(text);
    return table ? Buffer.byteLength(`\n\n${table}`) : 0;
  };
  return {
    fullBytes: fullBytes + tableBytes(hubTools.get(routingToolName).description),
    nameBytes,
    routingBytes: tableBytes(hubInstructions)
  };
}

async function readSchemaCatalog() {
  const servers = await readSchemaServers();
  let toolCount = 0;
  let fullSchemaBytes = 0;
  let cursorCatalogBytes = 0;
  let claudeCodeNameBytes = 0;

  for (const [serverName, tools] of Object.entries(servers)) {
    for (const tool of tools ?? []) {
      toolCount += 1;
      claudeCodeNameBytes += Buffer.byteLength(`mcp__${serverName}__${tool.name ?? ''}\n`);
      fullSchemaBytes += Buffer.byteLength(JSON.stringify(tool));
      const description = tool.description ?? '';
      cursorCatalogBytes +=
        Buffer.byteLength(tool.name ?? '') +
        Buffer.byteLength(
          description.length > cursorCatalogDescriptionLimit
            ? `${description.slice(0, cursorCatalogDescriptionLimit)}... [truncated]`
            : description
        ) +
        24;
    }
  }

  return {
    serverCount: Object.keys(servers).length,
    toolCount,
    fullSchemaBytes,
    cursorCatalogBytes,
    claudeCodeNameBytes
  };
}

registerHubTool(
  'mcphub_savings',
  {
    description:
      'Report McpHub call statistics and an honest context-size comparison against native deferred tool loading (Cursor, and Claude Code when it is the client).',
    inputSchema: {}
  },
  async () => {
    try {
      const catalog = await readSchemaCatalog();
      const sharedUsage = await readSharedUsage();
      const { byServer: serverUsage, ...totalUsage } = sharedUsage;
      const catalogSaved = Math.max(
        0,
        catalog.cursorCatalogBytes - hubCatalog.fullBytes
      );
      const claudeCodeHubBytes = hubCatalog.nameBytes + hubCatalog.routingBytes;
      const claudeCodeSaved = Math.max(0, catalog.claudeCodeNameBytes - claudeCodeHubBytes);
      const versusClaudeCodeDeferredLoading = {
        directCatalogBytes: catalog.claudeCodeNameBytes,
        hubCatalogBytes: claudeCodeHubBytes,
        savedBytes: claudeCodeSaved,
        approximateTokensSavedPerConversation: Math.round(claudeCodeSaved / 4),
        methodology:
          'Names against names: Claude Code lists deferred tools as mcp__<server>__<tool> and loads schemas on demand, for the direct catalog as for the 7 McpHub tools. The McpHub side also counts its routing table (the connected servers and what each is for), in context in every conversation. Not counted: usage costs on either side (schemas loaded on demand, mcphub_search results, extra round trips). Bytes divided by four; excludes prompts and tool results.'
      };
      const legacySaved = Math.max(
        0,
        catalog.fullSchemaBytes - hubCatalog.fullBytes
      );
      return textResult({
        client: callerName() || 'unknown',
        ...(isClaudeCodeClient() ? { versusClaudeCodeDeferredLoading } : {}),
        catalog: {
          servers: catalog.serverCount,
          tools: catalog.toolCount,
          hubExposedBytes: hubCatalog.fullBytes
        },
        versusCursorDeferredLoading: {
          directCatalogBytes: catalog.cursorCatalogBytes,
          savedBytes: catalogSaved,
          savedPercent: Number(
            ((catalogSaved / Math.max(1, catalog.cursorCatalogBytes)) * 100).toFixed(1)
          ),
          approximateTokensSavedPerConversation: Math.round(catalogSaved / 4),
          methodology:
            'Cursor loads tool names plus descriptions truncated to 200 chars and fetches schemas on demand. Bytes divided by four; excludes prompts and tool results.'
        },
        versusLegacyEagerLoading: {
          directSchemaBytes: catalog.fullSchemaBytes,
          savedBytes: legacySaved,
          approximateTokensSaved: Math.round(legacySaved / 4),
          methodology:
            'Only relevant for clients that still inject every inputSchema up front. Cursor is not one of them since January 2026.'
        },
        process: {
          transport: hubConnection?.transport ?? 'not connected',
          note:
            hubConnection?.transport === 'daemon'
              ? 'Child servers are shared with every Cursor window through the McpHub daemon.'
              : 'Child servers are spawned per Cursor window. Start the daemon (McpHub install) to share them.'
        },
        codeMode: {
          runs: sharedUsage.runs,
          callsInsideScripts: sharedUsage.runCalls,
          roundTripsSaved: Math.max(0, sharedUsage.runCalls - sharedUsage.runs),
          note: 'Each mcphub_run is one round trip, whatever the number of tool calls its script makes.'
        },
        perServer: {
          servers: Object.entries(serverUsage)
            .map(([server, { calls, resultBytes, rawBytes, measuredBytes, tokens, tokenBytes }]) => ({
              server,
              calls,
              resultBytes,
              approximateTokens: approximateTokens(resultBytes, tokens, tokenBytes),
              ...shapingSavings(rawBytes, measuredBytes)
            }))
            .sort((left, right) => right.approximateTokens - left.approximateTokens),
          shaping: shapingSavings(
            Object.values(serverUsage).reduce((sum, entry) => sum + countOf(entry.rawBytes), 0),
            Object.values(serverUsage).reduce((sum, entry) => sum + countOf(entry.measuredBytes), 0)
          ),
          note: 'Result bytes delivered to the agent by mcphub_call and mcphub_batch, after shaping, counted since this field was added. rawBytes is what the child server returned before shaping, counted since it was added (calls recorded earlier have no raw size and are left out of the savings). Calls made inside mcphub_run scripts are not attributed to a server. approximateTokens counts text at four bytes a token and each image by its pixels, as Claude bills it (ceil(width/28) x ceil(height/28), after downscaling to 2576 px and 4784 tokens); calls recorded before images were counted that way stay at bytes divided by four.'
        },
        actualUsage: totalUsage
      });
    } catch (error) {
      return textResult(errorMessage(error), true);
    }
  }
);

// Le hub relaie les skills d'au moins un serveur (`"serveSkills": true` dans son entrée de
// config.json), lu sans passer par le démon : aucun, et rien ne change au démarrage.
async function readRelaysServerSkills() {
  try {
    const config = JSON.parse(await readFile(hubConfigPath, 'utf8'));
    const servers = config?.mcpServers ?? config?.servers ?? {};
    return Object.values(servers).some((entry) => entry?.serveSkills === true && entry?.disabled !== true);
  } catch {
    return false;
  }
}

async function daemonJson(path, timeoutMs) {
  const token = await readAuthToken();
  const response = await fetch(new URL(path, daemonBaseUrl), {
    headers: { Authorization: `Bearer ${token}` },
    signal: AbortSignal.timeout(timeoutMs)
  });
  const payload = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new Error(payload?.error ?? `McpHub returned HTTP ${response.status} for ${path}`);
  }
  return payload;
}

// Les skills que livrent les serveurs, lues par le démon : seulement celles des serveurs que le
// projet du dossier de cette conversation peut appeler. Lister démarre ces serveurs.
const serverSkillsRelay = {
  async list() {
    await refreshProjects();
    const [, projectConfig] = resolveProject(undefined, process.cwd());
    const visible = serverVisibility(projectConfig, process.cwd());
    const listing = await daemonJson('/api/server-skills', 120_000);
    return {
      servers: (listing.servers ?? []).filter(({ server }) => visible(server)),
      errors: (listing.errors ?? []).filter(({ server }) => visible(server))
    };
  },
  readFile(server, uri) {
    const query = new URLSearchParams({ server, uri });
    return daemonJson(`/api/server-skills/file?${query}`, 60_000);
  }
};

routingEntries = await readRoutingEntries();

// Mesuré une fois, sur les outils tels que tools/list les décrit.
hubCatalog = measureHubCatalog();

// Les skills ne se servent qu'en révision 2026-07-28 chez Claude Code : serveStdio négocie la
// révision et sert aussi les clients plus anciens. Sans le réglage, rien ne change sur le fil.
const serveOwnSkills = await readServeSkillsSetting();
const relayServerSkills = await readRelaysServerSkills();
const agentSkills =
  serveOwnSkills || relayServerSkills
    ? await serveAgentSkills(agentsDirectory, logLine, {
        includeAgents: serveOwnSkills,
        relay: relayServerSkills ? serverSkillsRelay : undefined
      })
    : undefined;
if (agentSkills) {
  serveStdio(buildHubServer, {
    transport: holdCatalogRequests(
      announceSkills(new StdioServerTransport()),
      agentSkills.firstRead,
      skillsFirstReadWaitMs
    ),
    onerror: (error) => logLine(errorMessage(error))
  });
} else {
  await buildHubServer().connect(announceSkills(new StdioServerTransport()));
}
