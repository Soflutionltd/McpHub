// Routing table: the pure builder, then index.js started on throwaway hub homes. No daemon, no
// real servers, no user files. Run with `npm run test:routing`.
import assert from 'node:assert/strict';
import { copyFile, mkdir, mkdtemp, realpath, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { Client } from '@modelcontextprotocol/client';
import { StdioClientTransport } from '@modelcontextprotocol/client/stdio';
import { clientTarget } from './test-target.js';

import {
  announceRoutingInTools,
  buildRoutingTable,
  intentMaxChars,
  intentOf,
  readsInstructions,
  routingLead,
  routingServers,
  routingTextLimit,
  toolNamesPerServer
} from './routing.js';

const bytes = (text) => Buffer.byteLength(text);
const lines = (...parts) => parts.join('\n');

// --- The builder -----------------------------------------------------------------------------

assert.equal(buildRoutingTable([], 2000), '');

const servers = [
  { name: 'supabase', intent: 'Postgres databases: SQL, migrations, logs', calls: 3000 },
  { name: 'deepcrawl', intent: 'crawl a site and extract its pages', calls: 2 },
  { name: 'Exa', intent: 'web search', calls: 0 },
  { name: 'stripe', calls: 40 },
  { name: 'github' }
];
// One line per described server, then the names of the others: by name, whatever the usage, so
// the text stays the same from one conversation to the next.
const whole = lines(
  routingLead,
  'deepcrawl: crawl a site and extract its pages',
  'Exa: web search',
  'supabase: Postgres databases: SQL, migrations, logs',
  'Also connected: github, stripe.'
);
assert.equal(buildRoutingTable(servers, 2000), whole);
assert.equal(buildRoutingTable([...servers].reverse(), bytes(whole)), whole);

// Without any description, the names alone.
assert.equal(
  buildRoutingTable([{ name: 'stripe' }, { name: 'github' }], 2000),
  lines(routingLead, 'Connected: github, stripe.')
);

// One byte short: the most called server keeps only its name, agents already reach it. The one
// never called keeps its line.
assert.equal(
  buildRoutingTable(servers, bytes(whole) - 1),
  lines(
    routingLead,
    'deepcrawl: crawl a site and extract its pages',
    'Exa: web search',
    'Also connected: github, stripe, supabase.'
  )
);
// Equal usage: by name.
assert.equal(
  buildRoutingTable(
    [
      { name: 'beta', intent: 'second of the two servers here', calls: 7 },
      { name: 'alpha', intent: 'first of the two servers here', calls: 7 }
    ],
    bytes(lines(routingLead, 'alpha: first of the two servers here', 'beta: second of the two servers here')) - 1
  ),
  lines(routingLead, 'beta: second of the two servers here', 'Also connected: alpha.')
);

// Names that do not fit either leave the list, most called first, and the table says how many.
const many = Array.from({ length: 60 }, (_, index) => ({
  name: `server-${String(index).padStart(2, '0')}`,
  calls: index
}));
const tightBudget = bytes(routingLead) + 400;
const tight = buildRoutingTable(many, tightBudget);
assert.ok(bytes(tight) <= tightBudget, tight);
const kept = many.filter(({ name }) => tight.includes(name));
assert.ok(kept.length > 0 && kept.length < many.length, tight);
assert.deepEqual(
  kept.map(({ name }) => name),
  many.slice(0, kept.length).map(({ name }) => name)
);
assert.ok(
  tight.endsWith(` and ${many.length - kept.length} more (mcphub_status lists them all).`),
  tight
);
// A place too small for anything but the lead: no table rather than a lead about nothing.
assert.equal(buildRoutingTable(many, bytes(routingLead) + 10), '');
assert.equal(buildRoutingTable(servers, 10), '');

// The place is counted in bytes: an accent takes two.
const accented = [{ name: 'notes', intent: 'carnets et mémos' }];
const accentedTable = lines(routingLead, 'notes: carnets et mémos');
assert.equal(buildRoutingTable(accented, bytes(accentedTable)), accentedTable);
assert.equal(buildRoutingTable(accented, accentedTable.length), lines(routingLead, 'Connected: notes.'));

// Tool names fill the room left, one per described server in turn, by name; never on a server
// with no intent, never more than toolNamesPerServer, never past the budget.
const withTools = [
  { name: 'pdf', intent: 'PDF files', tools: ['pdf_merge', 'pdf_split', 'a', 'b', 'c', 'd', 'e'] },
  { name: 'db', intent: 'SQL', tools: ['execute_sql'] },
  { name: 'plain', tools: ['hidden_tool'] }
];
const roomy = buildRoutingTable(withTools, 2000);
assert.equal(
  roomy,
  lines(
    routingLead,
    'db: SQL (tools: execute_sql)',
    `pdf: PDF files (tools: pdf_merge, pdf_split, a, b, ${'c'})`,
    'Also connected: plain.'
  )
);
assert.equal(toolNamesPerServer, 5);
const bare = lines(routingLead, 'db: SQL', 'pdf: PDF files', 'Also connected: plain.');
assert.equal(buildRoutingTable(withTools, bytes(bare)), bare);
// Room for one name: the first server by name gets it.
const oneName = lines(routingLead, 'db: SQL (tools: execute_sql)', 'pdf: PDF files', 'Also connected: plain.');
assert.equal(buildRoutingTable(withTools, bytes(oneName)), oneName);
assert.equal(
  buildRoutingTable(withTools, bytes(oneName) + bytes(' (tools: pdf_merge)')),
  lines(routingLead, 'db: SQL (tools: execute_sql)', 'pdf: PDF files (tools: pdf_merge)', 'Also connected: plain.')
);

// --- What config.json gives ------------------------------------------------------------------

assert.equal(intentOf({ intent: '  web search  ' }), 'web search');
assert.equal(intentOf({ intent: 'x'.repeat(intentMaxChars) }), 'x'.repeat(intentMaxChars));
for (const invalid of [undefined, '', '   ', 42, ['web'], 'two\nlines', 'x'.repeat(intentMaxChars + 1)]) {
  assert.equal(intentOf({ intent: invalid }), undefined, String(invalid));
}
assert.equal(intentOf(undefined), undefined);

const hubConfig = {
  mcpServers: {
    supabase: { command: 'x', intent: 'Postgres databases' },
    exa: { url: 'https://example.com/mcp' },
    retired: { command: 'x', intent: 'gone', disabled: true },
    _note: { command: 'x', intent: 'a comment' },
    McpHub: { command: 'McpHub', intent: 'the hub itself' },
    broken: 'not an entry',
    secret: { command: 'x', intent: 'closed to this folder' }
  }
};
const usageOf = (name) => ({ supabase: 12 })[name] ?? 0;
const toolsOf = (name) => ({ supabase: ['execute_sql', 'list_tables'] })[name] ?? [];
assert.deepEqual(routingServers(hubConfig, (name) => name !== 'secret', usageOf, toolsOf), [
  { name: 'supabase', intent: 'Postgres databases', calls: 12, tools: ['execute_sql', 'list_tables'] },
  { name: 'exa', intent: undefined, calls: 0, tools: [] }
]);
// The other key the daemon reads, and a config without servers; no tool list: none named.
assert.deepEqual(routingServers({ servers: { exa: { command: 'x' } } }, () => true, usageOf), [
  { name: 'exa', intent: undefined, calls: 0, tools: [] }
]);
for (const empty of [{}, undefined, { mcpServers: [] }, { mcpServers: 'none' }]) {
  assert.deepEqual(routingServers(empty, () => true, usageOf), []);
}

// --- Which app gets it where -----------------------------------------------------------------

assert.equal(readsInstructions('claude-code'), true);
for (const app of ['claude-ai', 'cursor-vscode', 'some-new-app', '', undefined]) {
  assert.equal(readsInstructions(app), false, String(app));
}
const tools = [
  { name: 'mcphub_search', description: 'Find.' },
  { name: 'mcphub_call', description: 'Call.' }
];
// The table is the one that fits beside the description it follows.
const beside = [];
const tableBeside = (text) => {
  beside.push(text);
  return whole;
};
assert.deepEqual(announceRoutingInTools(tools, tableBeside, 'claude-ai'), [
  { name: 'mcphub_search', description: 'Find.' },
  { name: 'mcphub_call', description: `Call.\n\n${whole}` }
]);
assert.deepEqual(beside, ['Call.']);
// Claude Code reads the table in the instructions; without a table nothing changes.
assert.equal(announceRoutingInTools(tools, tableBeside, 'claude-code'), tools);
assert.deepEqual(announceRoutingInTools(tools, () => '', 'claude-ai'), tools);

// --- index.js on a hub home ------------------------------------------------------------------

const clientEntry = join(new URL('.', import.meta.url).pathname, process.env.MCPHUB_CLIENT_ENTRY ?? 'index.js');
// macOS resolves its temporary folder through a link: the project is matched on the real path.
const root = await realpath(await mkdtemp(join(tmpdir(), 'mcphub-routing-')));
const home = join(root, 'hub');
const acme = join(root, 'acme');
const elsewhere = join(root, 'elsewhere');
for (const folder of [home, acme, elsewhere]) await mkdir(folder);
await writeFile(
  join(home, 'config.json'),
  JSON.stringify({
    mcpServers: {
      supabase: { command: 'x', intent: 'Postgres databases: SQL, migrations, logs' },
      deepcrawl: { command: 'x', intent: 'crawl a site and extract its pages' },
      exa: { url: 'https://example.com/mcp' },
      retired: { command: 'x', intent: 'gone', disabled: true },
      'acme-crm': { command: 'x', intent: 'customer records of Acme' }
    }
  })
);
await writeFile(
  join(home, 'projects.json'),
  JSON.stringify({
    projects: { acme: { workspaces: [acme], allowedServers: ['supabase'], ownedServers: ['acme-crm'] } }
  })
);
await writeFile(
  join(home, 'client-usage-stats.json'),
  JSON.stringify({ byServer: { supabase: { calls: 50 }, Supabase: { calls: 3 } } })
);
await writeFile(
  join(home, 'schema-cache.json'),
  JSON.stringify({ servers: { supabase: [{ name: 'execute_sql', description: 'Run SQL.' }] } })
);

async function connect(name, cwd, hubHome = home) {
  const client = new Client({ name, version: '1.0.0' });
  const logs = [];
  const target = clientTarget(clientEntry);
  const transport = new StdioClientTransport({
    command: target.command,
    args: target.args,
    cwd,
    env: {
      ...process.env,
      ...target.env,
      HOME: root,
      MCPHUB_HOME: hubHome,
      // Nothing listens there: the table is read from the files, never from the daemon.
      MCPHUB_DAEMON_URL: 'http://127.0.0.1:9'
    },
    stderr: 'pipe'
  });
  transport.stderr?.on('data', (chunk) => logs.push(String(chunk)));
  await client.connect(transport);
  return { client, logs };
}

const callDescription = async (client) =>
  (await client.listTools()).tools.find((tool) => tool.name === 'mcphub_call').description;

const openTable = lines(
  routingLead,
  'deepcrawl: crawl a site and extract its pages',
  'supabase: Postgres databases: SQL, migrations, logs (tools: execute_sql)',
  'Also connected: exa.'
);
const acmeTable = lines(
  routingLead,
  'acme-crm: customer records of Acme',
  'supabase: Postgres databases: SQL, migrations, logs (tools: execute_sql)'
);

const connections = [];
try {
  // Outside any project: every enabled server, except the one a client owns.
  const claudeCode = await connect('claude-code', elsewhere);
  connections.push(claudeCode);
  const instructions = claudeCode.client.getInstructions();
  assert.ok(instructions.startsWith(`${openTable}\n\n`), instructions);
  assert.match(instructions, /pass fields .* and max_rows/);
  assert.ok(bytes(instructions) <= routingTextLimit, String(bytes(instructions)));
  // Claude Code reads its instructions: nothing is added to a description it pays for.
  assert.doesNotMatch(await callDescription(claudeCode.client), /Servers connected through McpHub/);
  // And the table is counted in what McpHub costs it.
  const savings = JSON.parse(
    (await claudeCode.client.callTool({ name: 'mcphub_savings', arguments: {} })).content[0].text
  );
  const names = (await claudeCode.client.listTools()).tools.map((tool) => `mcp__McpHub__${tool.name}\n`);
  assert.equal(
    savings.versusClaudeCodeDeferredLoading.hubCatalogBytes,
    bytes(names.join('')) + bytes(`\n\n${openTable}`)
  );

  // An app that shows its model the tools, not the instructions, also reads it in mcphub_call.
  const desktop = await connect('claude-ai', elsewhere);
  connections.push(desktop);
  assert.ok(desktop.client.getInstructions().startsWith(`${openTable}\n\n`));
  const described = await callDescription(desktop.client);
  assert.ok(described.endsWith(`\n\n${openTable}`), described);
  assert.ok(described.startsWith('Call one child MCP tool directly'), described);
  assert.ok(bytes(described) <= routingTextLimit, String(bytes(described)));

  // In a project folder: only what the project may call, with the server it owns.
  const inProject = await connect('claude-code', acme);
  connections.push(inProject);
  assert.ok(inProject.client.getInstructions().startsWith(`${acmeTable}\n\n`), inProject.client.getInstructions());

  // More servers than fit: the table is cut to the room each text leaves it, so the
  // instructions and the description both stay under the limit.
  const crowdedHome = join(root, 'crowded-hub');
  const bareHome = join(root, 'bare-hub');
  const crowd = Array.from({ length: 30 }, (_, index) => `server-${String(index + 1).padStart(2, '0')}`);
  for (const [hubHome, servers] of [
    [crowdedHome, crowd],
    [bareHome, []]
  ]) {
    await mkdir(hubHome);
    await writeFile(
      join(hubHome, 'config.json'),
      JSON.stringify({
        mcpServers: Object.fromEntries(servers.map((name) => [name, { command: 'x', intent: `what ${name} is for, `.repeat(3).slice(0, 60) }]))
      })
    );
    await writeFile(join(hubHome, 'schema-cache.json'), JSON.stringify({ servers: {} }));
  }
  const crowded = await connect('claude-code', elsewhere, crowdedHome);
  const crowdedDesktop = await connect('claude-ai', elsewhere, crowdedHome);
  const bare = await connect('claude-code', elsewhere, bareHome);
  connections.push(crowded, crowdedDesktop, bare);
  const crowdedInstructions = crowded.client.getInstructions();
  const crowdedDescription = await callDescription(crowdedDesktop.client);
  const inInstructions = crowdedInstructions.slice(0, crowdedInstructions.indexOf('\n\nOn mcphub_call'));
  const inDescription = crowdedDescription.slice(crowdedDescription.indexOf(routingLead));
  const linesOf = (table) => table.split('\n').filter((line) => /^server-\d\d: /.test(line)).length;
  assert.ok(bytes(crowdedInstructions) <= routingTextLimit, String(bytes(crowdedInstructions)));
  assert.ok(bytes(crowdedDescription) <= routingTextLimit, String(bytes(crowdedDescription)));
  // Some servers keep their line, the others their name: every one of them is still there. The
  // description is shorter than the advice of the instructions: its table keeps more lines.
  for (const table of [inInstructions, inDescription]) {
    assert.ok(linesOf(table) > 0 && linesOf(table) < crowd.length, table);
    for (const name of crowd) assert.ok(table.includes(name), `${name} missing from\n${table}`);
  }
  assert.ok(linesOf(inDescription) > linesOf(inInstructions), `${inDescription}\n\n${inInstructions}`);
  assert.equal(bare.client.getInstructions().startsWith('On mcphub_call '), true);
  // The table is counted where it is read: the instructions for Claude Code, the description
  // of mcphub_call for a client that loads the tool definitions.
  const savingsOf = async ({ client }) =>
    JSON.parse((await client.callTool({ name: 'mcphub_savings', arguments: {} })).content[0].text);
  const [crowdedSavings, bareSavings] = [await savingsOf(crowded), await savingsOf(bare)];
  assert.equal(
    crowdedSavings.versusClaudeCodeDeferredLoading.hubCatalogBytes -
      bareSavings.versusClaudeCodeDeferredLoading.hubCatalogBytes,
    bytes(`\n\n${inInstructions}`)
  );
  assert.equal(
    crowdedSavings.catalog.hubExposedBytes - bareSavings.catalog.hubExposedBytes,
    bytes(`\n\n${inDescription}`)
  );

  // An app that is told about the user's skills reads that line after the advice, and at the end
  // of the mcphub_call description: the table gives way, each text still fits.
  const skilledHome = join(root, 'skilled-hub');
  await mkdir(join(skilledHome, 'agents', 'skills', 'deploy'), { recursive: true });
  await writeFile(join(skilledHome, 'agents', 'skills', 'deploy', 'SKILL.md'), '---\nname: deploy\ndescription: Ship it.\n---\n');
  await copyFile(join(crowdedHome, 'config.json'), join(skilledHome, 'config.json'));
  await writeFile(join(skilledHome, 'schema-cache.json'), JSON.stringify({ servers: {} }));
  const skilled = await connect('claude-code', elsewhere, skilledHome);
  const skilledDesktop = await connect('claude-ai', elsewhere, skilledHome);
  connections.push(skilled, skilledDesktop);
  const skilledInstructions = skilled.client.getInstructions();
  assert.match(skilledInstructions, /max_rows.* The user has 1 agent skill \(playbooks\) [^\n]*$/s);
  assert.ok(bytes(skilledInstructions) <= routingTextLimit, String(bytes(skilledInstructions)));
  const besideNotice = skilledInstructions.slice(0, skilledInstructions.indexOf('\n\nOn mcphub_call'));
  assert.ok(linesOf(besideNotice) > 0 && linesOf(besideNotice) < linesOf(inInstructions), besideNotice);
  for (const name of crowd) assert.ok(besideNotice.includes(name), `${name} missing from\n${besideNotice}`);
  const skilledDescription = await callDescription(skilledDesktop.client);
  assert.match(skilledDescription, /Also serves the user's agent skills [^\n]*\n\nServers connected through McpHub/);
  assert.ok(bytes(skilledDescription) <= routingTextLimit, String(bytes(skilledDescription)));
  assert.ok(linesOf(skilledDescription) > 0 && linesOf(skilledDescription) < linesOf(inDescription), skilledDescription);

  // Nothing says which folders belong to a client (tenant accounts without projects.json), or
  // config.json cannot be read: no table, rather than one naming servers closed to this folder.
  // The advice is still there, and the reason is logged.
  const tenantHome = join(root, 'tenant-hub');
  await mkdir(join(tenantHome, 'tenants', 'acme'), { recursive: true });
  await writeFile(join(tenantHome, 'config.json'), JSON.stringify({ mcpServers: { exa: { command: 'x' } } }));
  const brokenHome = join(root, 'broken-hub');
  await mkdir(brokenHome);
  await writeFile(join(brokenHome, 'config.json'), '{ not json');
  for (const hubHome of [tenantHome, brokenHome]) {
    const closed = await connect('claude-ai', elsewhere, hubHome);
    connections.push(closed);
    assert.match(closed.client.getInstructions(), /^On mcphub_call .*pass fields .* and max_rows/, hubHome);
    assert.doesNotMatch(await callDescription(closed.client), /Servers connected through McpHub/, hubHome);
    assert.match(closed.logs.join(''), /routing table: left out/, hubHome);
  }

  // No config.json: the instructions of before, and no log about it.
  const emptyHome = join(root, 'empty');
  await mkdir(emptyHome);
  const empty = await connect('claude-ai', elsewhere, emptyHome);
  connections.push(empty);
  assert.match(empty.client.getInstructions(), /^On mcphub_call /);
  assert.doesNotMatch(empty.logs.join(''), /routing table/);
  assert.doesNotMatch(await callDescription(empty.client), /Servers connected through McpHub/);
} finally {
  await Promise.all(connections.map(({ client }) => client.close()));
  await rm(root, { recursive: true, force: true });
}

console.log('routing table tests: ok');
