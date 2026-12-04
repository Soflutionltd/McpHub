// Skills du dossier d'agents servies par le protocole MCP (extension
// io.modelcontextprotocol/skills) : un client qui la connaît, comme Claude Code, les liste sous
// <serveur>:<skill> (McpHub:<skill> avec l'entrée de config habituelle) sans qu'elles soient
// liées sur son disque.
//
// Mêmes sources et même ordre que le moteur Rust (src/agents/skills.rs) : skills/<nom> (perso)
// puis vendor/<nom> (tiers), un tiers du nom d'un perso étant écarté. Les skills des plugins n'y
// sont pas : un plugin s'installe dans l'application de l'agent, qui sert ses skills elle-même.
// Les noms acceptés, eux, sont ceux de la spécification Agent Skills, plus stricts que ceux du
// moteur (qui admet `_` et les majuscules) : une skill rangée sous un tel nom n'est pas servie.
// L'aide du SDK fait le reste (empreintes, front matter, lecture vérifiée, pagination,
// notification des changements).
import { createHash } from 'node:crypto';
import { statSync, watch } from 'node:fs';
import { lstat, readdir, readFile, realpath, stat } from 'node:fs/promises';
import { join, sep } from 'node:path';

import { SkillCatalogError, SkillsExtension } from '@modelcontextprotocol/server/ext/skills';

// Claude Code n'affiche que les 100 premières skills d'un serveur.
export const servedSkillLimit = 100;
// Nom d'une skill selon la spec Agent Skills, égal au nom de son dossier.
const skillNamePattern = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;
const skillNameMaxLength = 64;
const skillFolders = ['skills', 'vendor'];
// Au-delà, une skill est écartée : ce sont les seuils que le SDK ne fait que signaler.
export const skillFileLimit = 512;
export const skillByteLimit = 16 * 1024 * 1024;
// Fichiers que le moteur range à la racine d'un dossier de skill sans qu'ils en fassent partie :
// la provenance d'une skill de tiers (URL du dépôt amont, commit), jamais servie.
const engineFiles = new Set(['skill.source.json']);
// Méthodes qui lisent le catalogue : retenues tant que sa première lecture n'est pas finie.
const catalogMethods = new Set([
  'skills/list',
  'skills/get',
  'resources/list',
  'resources/read',
  'resources/directory/read'
]);
const skillUriPrefix = 'skill://';
const skillDigestPattern = /^sha256:[0-9a-f]{64}$/;
// Un enregistrement écrit plusieurs fichiers d'affilée : une seule relecture pour tous.
const reloadDebounceMs = 300;
// Sans surveillance de fichiers (dossier absent au démarrage, système qui la refuse), le dossier
// est comparé à intervalle fixe, sur un nombre borné d'entrées.
const pollIntervalMs = 5_000;
// Hors macOS et Windows, Node imite la surveillance récursive en posant un inotify par fichier.
// Un seul refus (fichier illisible : EACCES, quota d'inotify : ENOSPC) arrête la pose sans lever
// d'erreur ni émettre « error », et le reste du dossier n'est plus surveillé : la comparaison
// périodique tourne alors toujours, en plus de la surveillance.
const hasNativeRecursiveWatch = process.platform === 'darwin' || process.platform === 'win32';
const fingerprintEntryLimit = 20_000;

function isDirectory(path) {
  try {
    return statSync(path).isDirectory();
  } catch {
    return false;
  }
}

/**
 * Dossier d'agents, résolu comme le démon (src/agents/layout.rs) : MCPHUB_AGENTS_DIR ; sinon
 * <dossier du hub>/agents s'il existe ; sinon ~/.MemoryPilot/agents s'il existe (l'ancien
 * emplacement) ; sinon <dossier du hub>/agents (nouvelle installation).
 */
export function resolveAgentsDirectory({ env, hubDirectory, homeDirectory }) {
  const custom = env.MCPHUB_AGENTS_DIR;
  if (custom && custom.trim()) return custom;
  const hubAgents = join(hubDirectory, 'agents');
  const legacyAgents = join(homeDirectory, '.MemoryPilot', 'agents');
  return !isDirectory(hubAgents) && isDirectory(legacyAgents) ? legacyAgents : hubAgents;
}

// L'outil du manifeste derrière une application, d'après le nom qu'elle donne à l'initialisation
// (clientInfo.name) : même table que `tool_of_client` de src/agents/coverage.rs.
const clientTools = [
  ['claude-code', 'claude'],
  ['cursor', 'cursor'],
  ['codex', 'codex'],
  ['gemini', 'gemini'],
  ['visual studio code', 'copilot'],
  ['vscode', 'copilot'],
  ['copilot', 'copilot'],
  ['windsurf', 'windsurf'],
  ['devin', 'windsurf'],
  ['opencode', 'opencode'],
  ['cline', 'cline'],
  ['roo', 'roo']
];

// Outils branchés par `agents setup`, lus dans le manifeste du dossier d'agents. Aucun quand il
// est absent ou illisible.
async function wiredTools(agentsDirectory) {
  try {
    const tools = JSON.parse(await readFile(join(agentsDirectory, '.manifest.json'), 'utf8')).tools;
    return Array.isArray(tools) ? tools : [];
  } catch {
    return [];
  }
}

async function hasSkillFile(directory) {
  try {
    return (await stat(join(directory, 'SKILL.md'))).isFile();
  } catch {
    return false;
  }
}

// Nombre de skills que le démon liste (`list` de src/agents/skills.rs) : perso, tiers sans ceux
// du nom d'un perso, et skills de chaque plugin.
async function countSkills(agentsDirectory) {
  const visible = async (directory) =>
    (await sortedEntries(directory)).filter((entry) => !entry.name.startsWith('.'));
  const names = new Set();
  for (const folder of skillFolders) {
    for (const entry of await visible(join(agentsDirectory, folder))) {
      if (await hasSkillFile(join(agentsDirectory, folder, entry.name))) names.add(entry.name);
    }
  }
  let count = names.size;
  const plugins = join(agentsDirectory, 'plugins');
  for (const plugin of await visible(plugins)) {
    for (const entry of await visible(join(plugins, plugin.name, 'skills'))) {
      if (await hasSkillFile(join(plugins, plugin.name, 'skills', entry.name))) count += 1;
    }
  }
  return count;
}

// Nombre de skills à annoncer à une application (`clientInfo.name`) : 0 pour un outil branché
// (Claude Code, Cursor...), qui les reçoit sur disque, et quand il n'y en a aucun. Lu dans les
// fichiers, sans le démon : même règle que lui (`client_reads_skills_on_disk` de
// src/agents/sync.rs).
async function skillsToAnnounce(agentsDirectory, client) {
  try {
    const name = String(client ?? '').trim().toLowerCase();
    const tool = clientTools.find(([word]) => name.includes(word))?.[1];
    if (tool && (await wiredTools(agentsDirectory)).includes(tool)) return 0;
    return await countSkills(agentsDirectory);
  } catch {
    return 0;
  }
}

/**
 * La ligne qui annonce les skills à une application qui ne les lit pas sur son disque
 * (l'application Claude) : leur nombre et comment les demander au hub, jamais leur liste. Même
 * texte que le démon (`notice` de src/agents/skills.rs).
 */
export async function skillsNotice(agentsDirectory, client) {
  const count = await skillsToAnnounce(agentsDirectory, client);
  if (count === 0) return undefined;
  return `The user has ${count} agent skill${count === 1 ? '' : 's'} (playbooks) this app does not load by itself. List them: mcphub_call server "mcphub", tool "skills_list". Before a task one of them covers, read it: tool "skill_read", arguments {"name":"<skill>"}.`;
}

// L'outil dont la description porte l'annonce, et l'annonce : c'est par lui que les skills se
// listent et se lisent.
export const skillsToolName = 'mcphub_call';
export const skillsToolNote =
  ' Also serves the user\'s agent skills (playbooks, how-tos) this app does not load: server "mcphub", tool "skills_list" lists them, tool "skill_read" with arguments {"name":"<skill>"} reads one before a task it covers.';

/**
 * Les outils de tools/list pour cette application : l'annonce des skills à la fin de la
 * description de `skillsToolName` quand elle ne les lit pas sur son disque (l'application Claude
 * ne montre pas les instructions d'un serveur à son modèle, seulement ses outils). Pour un outil
 * branché, ou sans skill, la liste reçue, inchangée.
 */
export async function announceSkillsInTools(tools, agentsDirectory, client) {
  if ((await skillsToAnnounce(agentsDirectory, client)) === 0) return tools;
  return tools.map((tool) =>
    tool.name === skillsToolName
      ? { ...tool, description: `${tool.description ?? ''}${skillsToolNote}` }
      : tool
  );
}

function isInside(root, path) {
  return path === root || path.startsWith(`${root}${sep}`);
}

function byName(folders) {
  return new Map(folders.map((folder) => [folder.name, folder]));
}

async function sortedEntries(directory) {
  try {
    const entries = await readdir(directory, { withFileTypes: true });
    return entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  } catch (error) {
    if (error.code === 'ENOENT' || error.code === 'ENOTDIR') return [];
    throw error;
  }
}

// Chemin réel d'un fichier ordinaire resté dans `root` une fois ses liens résolus, sinon undefined.
async function regularFileInside(root, path) {
  try {
    const resolved = await realpath(path);
    return isInside(root, resolved) && (await stat(resolved)).isFile() ? resolved : undefined;
  } catch {
    return undefined;
  }
}

function isEngineFile(folder, path) {
  return [...engineFiles].some((name) => path === join(folder.directory, name));
}

// Enfants servis d'un dossier d'une skill, chaque fichier avec sa taille lue par stat, sans
// l'ouvrir. Un lien n'est suivi que vers un fichier ordinaire resté dans le dossier de sa skill.
async function servedChildren(folder, target, label, warn) {
  const children = [];
  for (const entry of await readdir(target, { withFileTypes: true })) {
    if (entry.name.startsWith('.')) continue;
    const path = join(target, entry.name);
    if (entry.isDirectory()) {
      children.push({ name: entry.name, kind: 'directory' });
      continue;
    }
    const file = entry.isFile()
      ? path
      : entry.isSymbolicLink()
        ? await regularFileInside(folder.directory, path)
        : undefined;
    if (!file) {
      warn(
        `${label}/${entry.name}`,
        'is a link out of the skill folder, a link to a folder or a special file (left out)'
      );
    } else if (!isEngineFile(folder, file)) {
      children.push({ name: entry.name, kind: 'file', size: (await stat(file)).size });
    }
  }
  return children;
}

// Pourquoi une skill dépasse les limites, sinon undefined. S'arrête au premier dépassement.
async function overLimitReason(folder, warn) {
  let fileCount = 0;
  let byteCount = 0;
  const pending = [{ target: folder.directory, label: folder.label }];
  while (pending.length > 0) {
    const { target, label } = pending.pop();
    for (const child of await servedChildren(folder, target, label, warn)) {
      if (child.kind === 'directory') {
        pending.push({ target: join(target, child.name), label: `${label}/${child.name}` });
        continue;
      }
      fileCount += 1;
      byteCount += child.size;
      if (fileCount > skillFileLimit) return `has more than ${skillFileLimit} files`;
      if (byteCount > skillByteLimit) {
        return `weighs more than ${skillByteLimit / (1024 * 1024)} MiB`;
      }
    }
  }
  return undefined;
}

// Dossiers de skill du dossier d'agents, perso d'abord puis tiers, chacun par ordre alphabétique.
async function findSkillFolders(agentsDirectory, warn) {
  let agentsRoot;
  try {
    agentsRoot = await realpath(agentsDirectory);
  } catch {
    return [];
  }
  const found = new Map();
  for (const folder of skillFolders) {
    for (const entry of await sortedEntries(join(agentsRoot, folder))) {
      const name = entry.name;
      if (name.startsWith('.') || found.has(name)) continue;
      const label = `${folder}/${name}`;
      let directory;
      try {
        directory = await realpath(join(agentsRoot, folder, name));
        if (!(await stat(directory)).isDirectory()) continue;
      } catch {
        continue;
      }
      if (!isInside(agentsRoot, directory)) {
        warn(label, 'is a link out of the agents folder (skill skipped)');
        continue;
      }
      if (!(await regularFileInside(directory, join(directory, 'SKILL.md')))) continue;
      if (name.length > skillNameMaxLength || !skillNamePattern.test(name)) {
        warn(
          label,
          'the folder name must be 1 to 64 lowercase letters, digits and single hyphens (skill skipped)'
        );
        continue;
      }
      const skillFolder = { name, label, directory };
      let refusal;
      try {
        refusal = await overLimitReason(skillFolder, warn);
      } catch (error) {
        refusal = `cannot be read: ${error instanceof Error ? error.message : String(error)}`;
      }
      if (refusal) {
        warn(label, `${refusal} (skill skipped)`);
        continue;
      }
      found.set(name, skillFolder);
    }
  }
  return [...found.values()];
}

// Une skill que livre un serveur (son skills/list relayé par le démon), vue comme un dossier :
// ses fichiers par chemin relatif, avec l'adresse, l'empreinte et la taille que le serveur
// annonce. Sinon undefined, avec la raison dans `warn`.
function relayedFolder(server, skill, warn) {
  const uri = typeof skill?.uri === 'string' ? skill.uri : '';
  const label = `${server}:${uri || '?'}`;
  if (!uri.endsWith('/SKILL.md')) {
    warn(label, 'is not the address of a SKILL.md (skill skipped)');
    return undefined;
  }
  const root = uri.slice(0, -'SKILL.md'.length);
  const name = root.slice(0, -1).split('/').pop() ?? '';
  if (name.length > skillNameMaxLength || !skillNamePattern.test(name)) {
    warn(label, 'its name must be 1 to 64 lowercase letters, digits and single hyphens (skill skipped)');
    return undefined;
  }
  if (!Array.isArray(skill.resources)) {
    warn(label, 'does not list its files in advance (skill skipped)');
    return undefined;
  }
  const files = new Map();
  let byteCount = 0;
  for (const resource of skill.resources) {
    const path = typeof resource?.uri === 'string' && resource.uri.startsWith(root)
      ? resource.uri.slice(root.length)
      : '';
    const segments = path.split('/');
    if (
      !path ||
      segments.some((segment) => segment === '' || segment === '.' || segment === '..') ||
      !skillDigestPattern.test(resource.digest ?? '') ||
      !Number.isSafeInteger(resource.size) ||
      resource.size < 0
    ) {
      warn(label, `lists a file outside its folder or without a sha256 digest and size: ${resource?.uri} (skill skipped)`);
      return undefined;
    }
    files.set(path, { uri: resource.uri, digest: resource.digest, size: resource.size });
    byteCount += resource.size;
  }
  if (!files.has('SKILL.md')) {
    warn(label, 'does not list its SKILL.md among its files (skill skipped)');
    return undefined;
  }
  if (files.size > skillFileLimit || byteCount > skillByteLimit) {
    warn(label, `has more than ${skillFileLimit} files or weighs more than ${skillByteLimit / (1024 * 1024)} MiB (skill skipped)`);
    return undefined;
  }
  return { name, label, relayed: { server, files } };
}

// Les skills que livrent les serveurs, après celles du dossier d'agents : une skill du même nom
// qu'une skill déjà retenue est écartée, la première gardée.
async function relayedFolders(relay, taken, warn) {
  let listing;
  try {
    listing = await relay.list();
  } catch (error) {
    warn('servers', `their skills are not served: ${error instanceof Error ? error.message : String(error)}`);
    return [];
  }
  for (const { server, error } of listing.errors ?? []) warn(server, `skills not served: ${error}`);
  const folders = [];
  for (const { server, skills } of listing.servers ?? []) {
    for (const skill of skills ?? []) {
      const folder = relayedFolder(server, skill, warn);
      if (!folder) continue;
      if (taken.has(folder.name)) {
        warn(folder.label, `a skill named ${folder.name} is already served (skill skipped)`);
        continue;
      }
      taken.add(folder.name);
      folders.push(folder);
    }
  }
  return folders;
}

// Le fichier `path` d'une skill relayée, lu chez son serveur, refusé s'il ne correspond pas à
// l'empreinte et à la taille que le serveur a annoncées.
async function readRelayedFile(relay, folder, path) {
  const file = folder.relayed.files.get(path);
  if (!file) throw new Error(`${path} is not a file of ${folder.label}`);
  const read = await relay.readFile(folder.relayed.server, file.uri);
  const contents = Array.isArray(read?.contents) ? read.contents : [];
  const content = contents.find((item) => item?.uri === file.uri) ?? contents[0];
  let bytes;
  if (typeof content?.blob === 'string') bytes = Buffer.from(content.blob, 'base64');
  else if (typeof content?.text === 'string') bytes = Buffer.from(content.text, 'utf8');
  else throw new Error(`${path}: its server returned no content`);
  const digest = `sha256:${createHash('sha256').update(bytes).digest('hex')}`;
  if (bytes.length !== file.size || digest !== file.digest) {
    throw new Error(`${path} does not match the digest and size its server announced`);
  }
  return bytes;
}

// Les fichiers et dossiers directement sous `directory` (chemin relatif, '' pour la racine)
// d'une skill relayée.
function relayedChildren(folder, directory) {
  const prefix = directory ? `${directory}/` : '';
  const children = new Map();
  for (const path of folder.relayed.files.keys()) {
    if (!path.startsWith(prefix)) continue;
    const [name, ...deeper] = path.slice(prefix.length).split('/');
    children.set(name, deeper.length > 0 ? 'directory' : 'file');
  }
  return [...children].map(([name, kind]) => ({ name, kind }));
}

// Les dossiers retenus, vus par l'aide du SDK comme un seul dossier de skills.
function skillFiles(selection, warn) {
  const locate = (path) => {
    const [name, ...rest] = path.split('/');
    const folder = selection.served.get(name);
    if (!folder || rest.some((segment) => segment === '' || segment === '.' || segment === '..')) {
      throw new TypeError(`${path} is not inside a served skill`);
    }
    return {
      folder,
      target: folder.relayed ? undefined : join(folder.directory, ...rest),
      label: [folder.label, ...rest].join('/')
    };
  };
  return {
    async list(directory) {
      if (directory === '') {
        return [...selection.served.keys()].map((name) => ({ name, kind: 'directory' }));
      }
      const { folder, target, label } = locate(directory);
      if (folder.relayed) {
        return relayedChildren(folder, directory.split('/').slice(1).join('/'));
      }
      const children = await servedChildren(folder, target, label, warn);
      return children.map(({ name, kind }) => ({ name, kind }));
    },
    async read(path) {
      const { folder, target } = locate(path);
      if (folder.relayed) {
        return readRelayedFile(selection.relay, folder, path.split('/').slice(1).join('/'));
      }
      const file = await regularFileInside(folder.directory, target);
      if (!file || isEngineFile(folder, file)) {
        throw new Error(`${path} is not a served file of its skill folder`);
      }
      // La taille est contrôlée avant toute ouverture : le fichier a pu grossir depuis le tri.
      const { size } = await stat(file);
      if (size > skillByteLimit) {
        throw new Error(`${path} weighs more than ${skillByteLimit / (1024 * 1024)} MiB`);
      }
      return readFile(file);
    }
  };
}

// Les premiers dossiers, dans l'ordre reçu, dont les skills publiées tiennent dans la limite. Un
// dossier sans skill valide ne compte pas ; une skill imbriquée compte avec son dossier.
function withinLimit(folders, publishedSkills, warn) {
  const publishedByFolder = new Map();
  for (const skill of publishedSkills) {
    const name = skill.uri.slice(skillUriPrefix.length).split('/')[0];
    publishedByFolder.set(name, (publishedByFolder.get(name) ?? 0) + 1);
  }
  const kept = [];
  const leftOut = [];
  let servedCount = 0;
  for (const folder of folders) {
    const count = publishedByFolder.get(folder.name) ?? 0;
    if (count === 0) continue;
    if (leftOut.length === 0 && servedCount + count <= servedSkillLimit) {
      kept.push(folder);
      servedCount += count;
    } else {
      leftOut.push(folder.name);
    }
  }
  if (leftOut.length > 0) {
    warn(
      'limit',
      `only ${servedCount} skills are served, the most a client lists for one server being ${servedSkillLimit} (yours first, then third-party ones, each in alphabetical order, then those servers ship); left out: ${leftOut.join(', ')}`
    );
  }
  return kept;
}

// Tailles et dates des fichiers des deux dossiers, pour savoir s'ils ont changé sans les relire.
async function folderFingerprint(agentsDirectory) {
  const lines = [];
  const pending = skillFolders.map((folder) => join(agentsDirectory, folder));
  while (pending.length > 0 && lines.length < fingerprintEntryLimit) {
    const directory = pending.pop();
    for (const entry of await sortedEntries(directory)) {
      if (entry.name.startsWith('.')) continue;
      const path = join(directory, entry.name);
      if (entry.isDirectory()) {
        pending.push(path);
        lines.push(path);
      } else {
        const info = await lstat(path).catch(() => undefined);
        lines.push(`${path}:${info?.size}:${info?.mtimeMs}`);
      }
    }
  }
  return lines.join('\n');
}

/**
 * Retient les requêtes qui lisent le catalogue tant que `firstRead` n'est pas finie, `waitMs` au
 * plus : passé ce délai elles sont servies avec ce qui est lu, et la suite arrive par
 * resources/list_changed. Tout le reste (initialize, outils) passe sans attendre.
 */
export function holdCatalogRequests(transport, firstRead, waitMs) {
  let catalogRead = false;
  void firstRead.then(() => {
    catalogRead = true;
  });
  const held = {
    start: () => transport.start(),
    send: (message, options) => transport.send(message, options),
    close: () => transport.close(),
    setProtocolVersion: (version) => transport.setProtocolVersion?.(version)
  };
  transport.onmessage = (message, extra) => {
    if (catalogRead || !catalogMethods.has(message.method)) {
      held.onmessage?.(message, extra);
      return;
    }
    let timer;
    const late = new Promise((resolve) => {
      timer = setTimeout(resolve, waitMs);
    });
    void Promise.race([firstRead, late]).then(() => {
      clearTimeout(timer);
      held.onmessage?.(message, extra);
    });
  };
  transport.onclose = () => held.onclose?.();
  transport.onerror = (error) => held.onerror?.(error);
  return held;
}

/**
 * Sert les skills de `agentsDirectory` et les garde à jour quand le dossier change. Rend tout de
 * suite un catalogue vide à attacher au serveur MCP ; `firstRead` se termine quand les skills y
 * sont. `log` reçoit une ligne par skill écartée et par dépassement d'une limite.
 *
 * `includeAgents` faux : le dossier d'agents n'est ni lu ni surveillé. `relay` ajoute les skills
 * que livrent les serveurs : `list()` rend `{servers: [{server, skills}], errors}` (le skills/list
 * de chacun), `readFile(server, uri)` le resources/read d'un de leurs fichiers. Elles sont lues
 * au démarrage puis à chaque relecture du dossier d'agents, jamais à intervalle : une lecture
 * démarre les serveurs qui les livrent, qui ne s'arrêteraient alors plus pour inactivité.
 */
export async function serveAgentSkills(agentsDirectory, log, { includeAgents = true, relay } = {}) {
  const selection = { served: new Map(), relay };
  let reading = false;
  // Un problème qui dure n'est signalé qu'une fois : les avertissements d'une lecture sont
  // comparés entre eux et à ceux de la lecture précédente.
  let lastWarnings = new Set();
  let currentWarnings;
  const warn = (path, message) => {
    const line = `${path}: ${message}`;
    if (currentWarnings) {
      const alreadyReported = currentWarnings.has(line) || lastWarnings.has(line);
      currentWarnings.add(line);
      if (alreadyReported) return;
    }
    log(`skills: ${line}`);
  };
  // Le catalogue vide du départ n'a rien à signaler.
  const onWarning = ({ path, message }) => {
    if (reading) warn(path, message);
  };
  let catalog = await SkillsExtension.load(skillFiles(selection, warn), {
    onWarning,
    pageSize: servedSkillLimit
  });

  // Lit les dossiers de `view`, ou relit `loaded`. Un fichier illisible fait échouer toute la
  // lecture du SDK : sa skill est écartée et la lecture reprend sans elle. Le SDK lit et hache
  // un fichier à la fois, sans bloquer la boucle d'événements.
  async function readCatalog(view, loaded) {
    for (;;) {
      try {
        if (loaded) {
          await loaded.reload();
          return loaded;
        }
        return await SkillsExtension.load(skillFiles(view, warn), {
          onWarning,
          pageSize: servedSkillLimit
        });
      } catch (error) {
        const problem =
          error instanceof SkillCatalogError
            ? error.problems.find(({ path }) => view.served.has(path.split('/')[0]))
            : undefined;
        if (!problem) throw error;
        const name = problem.path.split('/')[0];
        warn(view.served.get(name).label, `${problem.path} ${problem.message} (skill skipped)`);
        view.served.delete(name);
      }
    }
  }

  async function refresh() {
    reading = true;
    currentWarnings = new Set();
    try {
      const ownFolders = includeAgents ? await findSkillFolders(agentsDirectory, warn) : [];
      const folders = relay
        ? [...ownFolders, ...(await relayedFolders(relay, new Set(ownFolders.map(({ name }) => name)), warn))]
        : ownFolders;
      let served = folders;
      if (folders.length > servedSkillLimit) {
        // Seules les skills valides comptent dans la limite : une première lecture les désigne.
        const probe = await readCatalog({ served: byName(folders) });
        served = withinLimit(folders, probe.entries, warn);
      }
      selection.served = byName(served);
      catalog = await readCatalog(selection, catalog);
      if (catalog.entries.length > servedSkillLimit) {
        // Des skills imbriquées dans un dossier font dépasser sans que les dossiers dépassent.
        selection.served = byName(withinLimit(served, catalog.entries, warn));
        catalog = await readCatalog(selection, catalog);
      }
    } finally {
      lastWarnings = currentWarnings;
      currentWarnings = undefined;
    }
  }

  // Une relecture à la fois ; un échec garde le catalogue précédent, comme reload() du SDK.
  let refreshing = Promise.resolve();
  function queueRefresh() {
    refreshing = refreshing.then(refresh).catch((error) => {
      log(`skills: not reloaded: ${error instanceof Error ? error.message : String(error)}`);
    });
    return refreshing;
  }

  function watchForChanges() {
    const readFingerprint = () => folderFingerprint(agentsDirectory).catch(() => '');
    // Défini une fois la comparaison périodique lancée.
    let lastFingerprint;
    let debounce;
    const onChange = () => {
      clearTimeout(debounce);
      debounce = setTimeout(() => {
        // La relecture part de cet état du dossier : la comparaison ne la redemande pas.
        if (lastFingerprint) lastFingerprint = readFingerprint();
        void queueRefresh();
      }, reloadDebounceMs);
      debounce.unref();
    };
    const pollForChanges = () => {
      if (lastFingerprint) return;
      lastFingerprint = readFingerprint();
      const timer = setInterval(async () => {
        const previous = await lastFingerprint;
        const current = await readFingerprint();
        lastFingerprint = current;
        if (current !== previous) onChange();
      }, pollIntervalMs);
      timer.unref();
    };
    try {
      const watcher = watch(
        agentsDirectory,
        { recursive: true, persistent: false },
        (_event, file) => {
          if (file === null) return onChange();
          const segments = file.split(sep);
          if (skillFolders.includes(segments[0]) && !segments.some((segment) => segment.startsWith('.'))) {
            onChange();
          }
        }
      );
      watcher.on('error', () => {
        watcher.close();
        pollForChanges();
      });
    } catch {
      pollForChanges();
    }
    if (!hasNativeRecursiveWatch) pollForChanges();
  }

  return {
    catalog,
    firstRead: queueRefresh().then(() => {
      if (includeAgents) watchForChanges();
    })
  };
}
