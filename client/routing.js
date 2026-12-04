// Table d'aiguillage : les serveurs branchés derrière le hub et ce à quoi chacun sert, dite à
// l'agent dans les instructions du serveur et dans la description de mcphub_call. Sans elle un
// agent ne voit que sept outils génériques : rien ne lui dit qu'un serveur couvre sa tâche, il
// passe par un outil intégré ou conclut que la capacité manque.

// Claude Code coupe à 2 048 caractères les instructions d'un serveur et la description d'un
// outil : tout texte qui porte la table reste sous cette limite, comptée en octets.
export const routingTextLimit = 2000;

// Longueur maximale d'un `intent`, même règle que le démon (src/routing.rs).
export const intentMaxChars = 100;

// Noms d'outils ajoutés, au plus, à la ligne d'un serveur décrit : les premiers qu'il liste.
// Un agent qui lit « pdf_merge » sait que la fusion est là ; une description générale ne le
// lui dit pas toujours.
export const toolNamesPerServer = 5;

export const routingLead =
  'Servers connected through McpHub, called with mcphub_call. When one covers the task, use it instead of a built-in web tool or a CLI. If none seems to, run mcphub_search before concluding that a capability is missing.';

const bytes = (text) => Buffer.byteLength(text);

// Ordre d'affichage : le nom, sans la casse. Il ne dépend pas de l'usage, pour qu'une table qui
// tient dans sa place garde le même texte d'une conversation à l'autre.
function byName(left, right) {
  const lower = [left.name.toLowerCase(), right.name.toLowerCase()];
  if (lower[0] !== lower[1]) return lower[0] < lower[1] ? -1 : 1;
  if (left.name === right.name) return 0;
  return left.name < right.name ? -1 : 1;
}

// Le serveur le plus appelé cède sa place en premier : les agents le trouvent déjà. Un serveur
// jamais appelé garde sa ligne, c'est lui que la table doit faire connaître.
function mostCalled(servers) {
  return servers.reduce((most, server) =>
    server.calls > most.calls || (server.calls === most.calls && byName(server, most) < 0) ? server : most
  );
}

/**
 * L'`intent` d'une entrée de config.json : une ligne courte qui dit à quoi sert le serveur.
 * Absent ou invalide (le démon, lui, refuse la config) : `undefined`.
 */
export function intentOf(entry) {
  const intent = typeof entry?.intent === 'string' ? entry.intent.trim() : '';
  if (intent === '' || intent.length > intentMaxChars || /[\r\n]/.test(intent)) return undefined;
  return intent;
}

/**
 * La table d'aiguillage de `servers` (`{ name, intent, calls, tools }`), en `budget` octets au
 * plus : une ligne `serveur: à quoi il sert` par serveur décrit, puis le nom des autres. Quand
 * tout ne tient pas, les serveurs les plus appelés ne gardent que leur nom, puis sortent de la
 * liste, et la table dit combien manquent. La place qui reste donne aux serveurs décrits les
 * noms de leurs premiers outils, un à la fois chacun à leur tour, par nom. Aucun serveur, ou une
 * place trop petite : chaîne vide.
 */
export function buildRoutingTable(servers, budget) {
  const known = servers.map(({ name, intent, calls, tools }) => ({
    name,
    intent,
    calls: Number.isFinite(calls) && calls > 0 ? calls : 0,
    tools: Array.isArray(tools) ? tools.slice(0, toolNamesPerServer) : [],
    shown: 0
  }));
  const described = known.filter((server) => server.intent).sort(byName);
  const named = known.filter((server) => !server.intent).sort(byName);
  let left = 0;

  const render = () => {
    const names = named.map((server) => server.name).join(', ');
    const more = left > 0 ? `${names ? ' and ' : ''}${left} more (mcphub_status lists them all)` : '';
    return [
      routingLead,
      ...described.map((server) => `${server.name}: ${server.intent}${toolsNote(server)}`),
      names || more ? `${described.length > 0 ? 'Also connected' : 'Connected'}: ${names}${more}.` : ''
    ]
      .filter(Boolean)
      .join('\n');
  };

  if (known.length === 0) return '';
  while (bytes(render()) > budget) {
    if (described.length > 0) {
      const server = mostCalled(described);
      described.splice(described.indexOf(server), 1);
      named.push(server);
      named.sort(byName);
    } else if (named.length > 0) {
      named.splice(named.indexOf(mostCalled(named)), 1);
      left += 1;
    } else {
      return '';
    }
  }
  for (let grew = true; grew; ) {
    grew = false;
    for (const server of described) {
      if (server.shown >= server.tools.length) continue;
      server.shown += 1;
      if (bytes(render()) > budget) server.shown -= 1;
      else grew = true;
    }
  }
  return render();
}

function toolsNote(server) {
  if (server.shown === 0) return '';
  return ` (tools: ${server.tools.slice(0, server.shown).join(', ')})`;
}

// Le hub listé sous son nom dans sa propre config n'est pas un serveur. Le démon l'écarte
// aussi quand la commande de l'entrée le lance, sous un autre nom : ce cas-là reste nommé ici.
const selfNames = new Set(['mcphub', 'mcp-hub', 'mcp-on-demand']);

/**
 * Les serveurs de la table, lus dans config.json : ceux qui sont activés et que `visible`
 * laisse passer, avec leur nombre d'appels (`callsOf`, d'après les statistiques d'usage) et le
 * nom de leurs outils dans l'ordre où ils les listent (`toolsOf`, d'après le cache des schémas).
 */
export function routingServers(config, visible, callsOf, toolsOf = () => []) {
  const servers = config?.mcpServers ?? config?.servers ?? {};
  if (servers === null || typeof servers !== 'object' || Array.isArray(servers)) return [];
  return Object.entries(servers)
    .filter(
      ([name, entry]) =>
        !name.startsWith('_') &&
        !selfNames.has(name.toLowerCase()) &&
        entry !== null &&
        typeof entry === 'object' &&
        entry.disabled !== true &&
        visible(name)
    )
    .map(([name, entry]) => ({
      name,
      intent: intentOf(entry),
      calls: callsOf(name),
      tools: toolsOf(name)
    }));
}

// Claude Code montre à son modèle les instructions d'un serveur dans chaque conversation : la
// table y suffit. Les autres applications (l'application Claude ne montre que les outils) la
// reçoivent aussi dans la description de mcphub_call.
export function readsInstructions(client) {
  return /^claude-code/i.test(String(client ?? ''));
}

export const routingToolName = 'mcphub_call';

/**
 * Les outils de tools/list pour cette application : la table à la fin de la description de
 * `routingToolName`, sauf pour celle qui la lit déjà dans les instructions. `tableBeside` rend
 * la table qui tient à côté d'un texte (chaîne vide : la liste reçue, inchangée).
 */
export function announceRoutingInTools(tools, tableBeside, client) {
  if (readsInstructions(client)) return tools;
  return tools.map((tool) => {
    if (tool.name !== routingToolName) return tool;
    const description = tool.description ?? '';
    const table = tableBeside(description);
    return table ? { ...tool, description: `${description}\n\n${table}` } : tool;
  });
}
