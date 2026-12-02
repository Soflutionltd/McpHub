// Skills du dossier d'agents servies par le protocole MCP (extension
// io.modelcontextprotocol/skills) : un client qui la connaît, comme Claude Code, les liste sous
// mcphub:<skill> sans qu'elles soient liées sur son disque.
//
// Mêmes sources et même ordre que le moteur Rust (src/agents/skills.rs) : skills/<nom> (perso)
// puis vendor/<nom> (tiers), un tiers du nom d'un perso étant écarté. Les skills des plugins n'y
// sont pas : un plugin s'installe dans l'application de l'agent, qui sert ses skills elle-même.
// L'aide du SDK fait le reste (empreintes, front matter, lecture vérifiée, pagination).
import { watch } from 'node:fs';
import { lstat, readdir, readFile, realpath, stat } from 'node:fs/promises';
import { join, sep } from 'node:path';

import { SkillCatalogError, SkillsExtension } from '@modelcontextprotocol/server/ext/skills';

// Claude Code n'affiche que les 100 premières skills d'un serveur.
export const servedSkillLimit = 100;
// Nom d'une skill selon la spec Agent Skills, égal au nom de son dossier.
const skillNamePattern = /^[a-z0-9]+(?:-[a-z0-9]+)*$/;
const skillNameMaxLength = 64;
const skillFolders = ['skills', 'vendor'];
const skillUriPrefix = 'skill://';
// Un enregistrement écrit plusieurs fichiers d'affilée : une seule relecture pour tous.
const reloadDebounceMs = 300;
// Sans surveillance de fichiers (dossier absent au démarrage, système qui la refuse), le dossier
// est comparé à intervalle fixe, sur un nombre borné d'entrées.
const pollIntervalMs = 5_000;
const fingerprintEntryLimit = 20_000;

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
      found.set(name, { name, label, directory });
    }
  }
  return [...found.values()];
}

// Les dossiers retenus, vus par l'aide du SDK comme un seul dossier de skills. Un lien n'est
// suivi que vers un fichier ordinaire resté dans le dossier de sa skill.
function skillFiles(selection, warn) {
  const locate = (path) => {
    const [name, ...rest] = path.split('/');
    const folder = selection.served.get(name);
    if (!folder || rest.some((segment) => segment === '' || segment === '.' || segment === '..')) {
      throw new TypeError(`${path} is not inside a served skill`);
    }
    return {
      folder,
      target: join(folder.directory, ...rest),
      label: [folder.label, ...rest].join('/')
    };
  };
  return {
    async list(directory) {
      if (directory === '') {
        return [...selection.served.keys()].map((name) => ({ name, kind: 'directory' }));
      }
      const { folder, target, label } = locate(directory);
      const children = [];
      for (const entry of await readdir(target, { withFileTypes: true })) {
        if (entry.name.startsWith('.')) continue;
        if (entry.isDirectory()) {
          children.push({ name: entry.name, kind: 'directory' });
        } else if (
          entry.isFile() ||
          (entry.isSymbolicLink() &&
            (await regularFileInside(folder.directory, join(target, entry.name))))
        ) {
          children.push({ name: entry.name, kind: 'file' });
        } else {
          warn(
            `${label}/${entry.name}`,
            'is a link out of the skill folder, a link to a folder or a special file (left out)'
          );
        }
      }
      return children;
    },
    async read(path) {
      const { folder, target } = locate(path);
      const file = await regularFileInside(folder.directory, target);
      if (!file) throw new Error(`${path} is not a regular file inside its skill folder`);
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
      `only ${servedCount} skills are served, the most a client lists for one server being ${servedSkillLimit} (yours first, then third-party ones, each in alphabetical order); left out: ${leftOut.join(', ')}`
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
 * Lit les skills de `agentsDirectory` et les garde à jour quand le dossier change. `log` reçoit
 * une ligne par skill écartée et par dépassement de la limite.
 */
export function serveAgentSkills(agentsDirectory, log) {
  const selection = { served: new Map() };
  let catalog;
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
  const onWarning = ({ path, message }) => warn(path, message);

  // Lit les dossiers de `view`, ou relit `loaded`. Un fichier illisible fait échouer toute la
  // lecture du SDK : sa skill est écartée et la lecture reprend sans elle.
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
    currentWarnings = new Set();
    try {
      const folders = await findSkillFolders(agentsDirectory, warn);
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

  function pollForChanges(onChange) {
    const readFingerprint = () => folderFingerprint(agentsDirectory).catch(() => '');
    let lastFingerprint = readFingerprint();
    const timer = setInterval(async () => {
      const previous = await lastFingerprint;
      const current = await readFingerprint();
      lastFingerprint = current;
      if (current !== previous) onChange();
    }, pollIntervalMs);
    timer.unref();
  }

  function watchForChanges() {
    let debounce;
    const onChange = () => {
      clearTimeout(debounce);
      debounce = setTimeout(queueRefresh, reloadDebounceMs);
      debounce.unref();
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
        pollForChanges(onChange);
      });
    } catch {
      pollForChanges(onChange);
    }
  }

  const firstLoad = queueRefresh().then(watchForChanges);

  return {
    /**
     * Le catalogue à attacher au serveur MCP, ou undefined s'il n'est pas lu au bout de
     * `budgetMs` : le démarrage du serveur n'attend pas davantage.
     */
    async catalogWithin(budgetMs) {
      let timer;
      const late = new Promise((resolve) => {
        timer = setTimeout(resolve, budgetMs);
      });
      await Promise.race([firstLoad, late]).finally(() => clearTimeout(timer));
      return catalog;
    }
  };
}
