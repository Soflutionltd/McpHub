// Skills over MCP (extension io.modelcontextprotocol/skills): index.js against a throwaway
// agents folder and a fake daemon that only answers its HTTP API. No real servers, no user
// files. Run with `npm run test:skills`.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmod, mkdir, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { createServer as createTcpServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { Client } from '@modelcontextprotocol/client';
import { SkillsClient } from '@modelcontextprotocol/client/ext/skills';
import { StdioClientTransport } from '@modelcontextprotocol/client/stdio';
import { clientTarget, nativeBinary } from './test-target.js';

const skillsExtension = 'io.modelcontextprotocol/skills';
const modernRevision = '2026-07-28';
const hubToolNames = [
  'mcphub_batch',
  'mcphub_bootstrap',
  'mcphub_call',
  'mcphub_run',
  'mcphub_savings',
  'mcphub_search',
  'mcphub_status'
];
const clientEntry = process.env.MCPHUB_CLIENT_ENTRY ?? 'index.js';
const clientDirectory = new URL('.', import.meta.url).pathname;
const token = 'mcphub_test_token';

// The daemon's HTTP API, as far as mcphub_status reads it. The skills setting itself is read
// from config.json, never from the daemon.
// Skills a server ships, as the daemon relays them (GET /api/server-skills and its file reads).
const shippedSkillMd = skillMarkdown('fill-forms', 'Fill PDF forms with the docs server.');
const shippedGuideMd = '# Fields\n\nOne per line.\n';
const tamperedSkillMd = skillMarkdown('tampered', 'Its bytes do not match its digest.');
const shippedFiles = new Map([
  ['skill://fill-forms/SKILL.md', shippedSkillMd],
  ['skill://fill-forms/guide/FIELDS.md', shippedGuideMd],
  ['skill://tampered/SKILL.md', `${tamperedSkillMd}changed after listing\n`]
]);
const serverSkills = {
  servers: [
    {
      server: 'docs',
      skills: [
        {
          uri: 'skill://fill-forms/SKILL.md',
          frontmatter: { name: 'fill-forms', description: 'Fill PDF forms with the docs server.' },
          resources: [
            resourceEntry('skill://fill-forms/SKILL.md', shippedSkillMd),
            resourceEntry('skill://fill-forms/guide/FIELDS.md', shippedGuideMd)
          ]
        },
        {
          uri: 'skill://tampered/SKILL.md',
          frontmatter: { name: 'tampered', description: 'Its bytes do not match its digest.' },
          resources: [resourceEntry('skill://tampered/SKILL.md', tamperedSkillMd)]
        }
      ]
    }
  ],
  errors: []
};

const daemon = createServer((req, res) => {
  const url = new URL(req.url, 'http://daemon');
  if (req.headers.authorization === `Bearer ${token}` && url.pathname === '/api/server-skills') {
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(serverSkills));
    return;
  }
  if (req.headers.authorization === `Bearer ${token}` && url.pathname === '/api/server-skills/file') {
    const uri = url.searchParams.get('uri');
    const text = url.searchParams.get('server') === 'docs' ? shippedFiles.get(uri) : undefined;
    res
      .writeHead(text === undefined ? 502 : 200, { 'Content-Type': 'application/json' })
      .end(JSON.stringify(text === undefined ? { error: 'unknown file' } : { contents: [{ uri, text }] }));
    return;
  }
  if (req.headers.authorization !== `Bearer ${token}` || req.url !== '/api/servers') {
    res.writeHead(req.url === '/api/servers' ? 401 : 404).end();
    return;
  }
  const body = { servers: [], settings: { mode: 'discover' }, totalTools: 0, cacheExists: false };
  res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(body));
});
await new Promise((resolve) => daemon.listen(0, '127.0.0.1', resolve));
// A daemon that accepts connections and never answers.
const muteDaemon = createTcpServer(() => {});
await new Promise((resolve) => muteDaemon.listen(0, '127.0.0.1', resolve));

const sandbox = await mkdtemp(join(tmpdir(), 'mcphub-skills-'));
const hubHome = join(sandbox, 'hub');
await mkdir(hubHome);
await writeFile(join(hubHome, 'auth-token'), token);
await writeFile(join(hubHome, 'schema-cache.json'), JSON.stringify({ servers: {} }));
const hubConfigPath = join(hubHome, 'config.json');

function writeHubConfig(settings, mcpServers = {}) {
  return writeFile(hubConfigPath, JSON.stringify({ mcpServers, settings }));
}
await writeHubConfig({ mode: 'discover', agents: { serveSkills: true } });

function clientEnv(agentsDirectory, extra = {}) {
  const env = {
    ...process.env,
    HOME: sandbox,
    MCPHUB_HOME: hubHome,
    MCPHUB_DAEMON_URL: `http://127.0.0.1:${daemon.address().port}`,
    MCPHUB_AGENTS_DIR: agentsDirectory,
    ...extra
  };
  if (!('MCPHUB_SERVE_SKILLS' in extra)) delete env.MCPHUB_SERVE_SKILLS;
  return env;
}

function skillMarkdown(name, description, extraFrontmatter = '') {
  return `---\nname: ${name}\ndescription: ${description}\n${extraFrontmatter}---\n# ${name}\n`;
}

async function writeSkill(agentsDirectory, folder, name, files) {
  const directory = join(agentsDirectory, folder, name);
  for (const [path, content] of Object.entries(files)) {
    await mkdir(join(directory, path, '..'), { recursive: true });
    await writeFile(join(directory, path), content);
  }
  return directory;
}

function resourceEntry(uri, content) {
  const bytes = Buffer.from(content);
  return {
    uri,
    digest: `sha256:${createHash('sha256').update(bytes).digest('hex')}`,
    size: bytes.byteLength
  };
}

// A raw JSON-RPC connection over stdio: what goes on the wire is asserted as is, without an SDK
// client reshaping it.
class RawConnection {
  constructor(env) {
    this.startedAt = performance.now();
    const target = clientTarget(clientEntry);
    this.child = spawn(target.command, target.args, {
      cwd: clientDirectory,
      env: { ...env, ...target.env },
      stdio: ['pipe', 'pipe', 'pipe']
    });
    this.stderr = '';
    this.child.stderr.on('data', (chunk) => {
      this.stderr += chunk;
    });
    this.nextId = 1;
    this.waiting = new Map();
    this.notifications = [];
    let buffer = '';
    this.child.stdout.on('data', (chunk) => {
      buffer += chunk;
      for (let end = buffer.indexOf('\n'); end >= 0; end = buffer.indexOf('\n')) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 1);
        if (!line.trim()) continue;
        const message = JSON.parse(line);
        if (message.id !== undefined && this.waiting.has(message.id)) {
          this.waiting.get(message.id)(message);
          this.waiting.delete(message.id);
        } else {
          this.notifications.push(message);
        }
      }
    });
  }

  send(message) {
    this.child.stdin.write(`${JSON.stringify(message)}\n`);
  }

  /** The whole JSON-RPC response, error included. */
  request(method, params) {
    const id = this.nextId++;
    const answer = new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`No answer to ${method} after 10 s. stderr: ${this.stderr}`)),
        10_000
      );
      this.waiting.set(id, (message) => {
        clearTimeout(timer);
        resolve(message);
      });
    });
    this.send({ jsonrpc: '2.0', id, method, ...(params ? { params } : {}) });
    return answer;
  }

  close() {
    this.child.kill();
  }
}

// Revision 2026-07-28: no initialize, every request carries its envelope.
class ModernConnection extends RawConnection {
  appName = 'claude-code';

  request(method, params = {}) {
    return super.request(method, {
      ...params,
      _meta: {
        'io.modelcontextprotocol/protocolVersion': modernRevision,
        'io.modelcontextprotocol/clientInfo': { name: this.appName, version: '2.1.331' },
        'io.modelcontextprotocol/clientCapabilities': {}
      }
    });
  }
}

async function eventually(check, description) {
  const deadline = Date.now() + 15_000;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`Timed out waiting for: ${description}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

function skillNames(listResponse) {
  return listResponse.result.skills.map((skill) => skill.frontmatter.name);
}

const connections = [];
function open(Connection, env) {
  const connection = new Connection(env);
  connections.push(connection);
  return connection;
}

try {
  // -------------------------------------------------------------------------
  // A small agents folder: yours, third-party, and everything that must stay out.
  // -------------------------------------------------------------------------
  const agents = join(sandbox, 'agents');
  const gitWorkflowMd = skillMarkdown('git-workflow', 'Follow the team Git workflow.');
  const reviewMd = '# Review\n\nTwo approvals.\n';
  const pdfToolsMd = skillMarkdown(
    'pdf-tools',
    '"Work with PDF files: extract, merge."',
    'license: MIT\nmetadata:\n  author: someone\n'
  );
  const linkedMd = skillMarkdown('linked', 'Has links.');
  await writeSkill(agents, 'skills', 'git-workflow', {
    'SKILL.md': gitWorkflowMd,
    'references/REVIEW.md': reviewMd,
    '.DS_Store': 'hidden'
  });
  await writeSkill(agents, 'vendor', 'pdf-tools', { 'SKILL.md': pdfToolsMd });
  // A third-party skill named like one of yours is left aside.
  await writeSkill(agents, 'vendor', 'git-workflow', {
    'SKILL.md': skillMarkdown('git-workflow', 'Shadowed by yours.')
  });
  // Invalid: folder name outside the spec, frontmatter name different from the folder, no
  // description, no SKILL.md.
  await writeSkill(agents, 'skills', 'Bad_Name', { 'SKILL.md': skillMarkdown('Bad_Name', 'x') });
  await writeSkill(agents, 'skills', 'mismatch', { 'SKILL.md': skillMarkdown('other', 'x') });
  await writeSkill(agents, 'skills', 'no-description', { 'SKILL.md': '---\nname: no-description\n---\n' });
  await writeSkill(agents, 'skills', 'not-a-skill', { 'README.md': 'nothing here' });
  // A file that cannot be read takes its own skill out, not the others.
  const locked = await writeSkill(agents, 'skills', 'locked', {
    'SKILL.md': skillMarkdown('locked', 'x'),
    'private.md': 'unreadable'
  });
  await chmod(join(locked, 'private.md'), 0o000);
  // Plugins install natively: their skills are not served.
  await writeSkill(agents, 'plugins/demo/skills', 'from-plugin', {
    'SKILL.md': skillMarkdown('from-plugin', 'x')
  });
  // Links: followed to a regular file inside the skill folder, never out of it.
  const outside = join(sandbox, 'outside');
  await mkdir(outside);
  await writeFile(join(outside, 'secret.md'), 'not yours to serve');
  await writeSkill(outside, '.', 'escaped', { 'SKILL.md': skillMarkdown('escaped', 'x') });
  const linked = await writeSkill(agents, 'skills', 'linked', {
    'SKILL.md': linkedMd,
    'notes/real.md': 'real notes\n'
  });
  await symlink(join(linked, 'notes', 'real.md'), join(linked, 'alias.md'));
  await symlink(join(outside, 'secret.md'), join(linked, 'secret.md'));
  await symlink(outside, join(linked, 'outside-folder'));
  await symlink(join(outside, 'escaped'), join(agents, 'skills', 'escaped'));

  const gitWorkflowEntry = {
    uri: 'skill://git-workflow/SKILL.md',
    frontmatter: { name: 'git-workflow', description: 'Follow the team Git workflow.' },
    resources: [
      resourceEntry('skill://git-workflow/SKILL.md', gitWorkflowMd),
      resourceEntry('skill://git-workflow/references/REVIEW.md', reviewMd)
    ]
  };
  const linkedEntry = {
    uri: 'skill://linked/SKILL.md',
    frontmatter: { name: 'linked', description: 'Has links.' },
    resources: [
      resourceEntry('skill://linked/SKILL.md', linkedMd),
      resourceEntry('skill://linked/alias.md', 'real notes\n'),
      resourceEntry('skill://linked/notes/real.md', 'real notes\n')
    ]
  };
  const pdfToolsEntry = {
    uri: 'skill://pdf-tools/SKILL.md',
    // The frontmatter verbatim, every field the author wrote.
    frontmatter: {
      name: 'pdf-tools',
      description: 'Work with PDF files: extract, merge.',
      license: 'MIT',
      metadata: { author: 'someone' }
    },
    resources: [resourceEntry('skill://pdf-tools/SKILL.md', pdfToolsMd)]
  };

  // -------------------------------------------------------------------------
  // Setting on (read from the daemon), revision 2026-07-28.
  // -------------------------------------------------------------------------
  const modern = open(ModernConnection, clientEnv(agents));
  const discovered = await modern.request('server/discover');
  assert.deepEqual(discovered.result.supportedVersions, [modernRevision]);
  assert.deepEqual(discovered.result.capabilities.extensions, {
    [skillsExtension]: { directoryRead: true }
  });
  assert.equal(discovered.result.capabilities.tools.listChanged, true);
  assert.match(discovered.result.instructions, /mcphub_call/);

  const listed = await modern.request('skills/list');
  assert.deepEqual(listed.result.skills, [gitWorkflowEntry, linkedEntry, pdfToolsEntry]);
  assert.equal(listed.result.resultType, 'complete');
  assert.equal(listed.result.ttlMs, 0);
  assert.equal(listed.result.cacheScope, 'private');
  assert.equal(listed.result.nextCursor, undefined);
  for (const skill of listed.result.skills) {
    for (const resource of skill.resources) assert.match(resource.digest, /^sha256:[0-9a-f]{64}$/);
  }

  const got = await modern.request('skills/get', { uri: 'skill://pdf-tools/SKILL.md' });
  assert.deepEqual(got.result.skill, pdfToolsEntry);
  assert.equal(got.result.resultType, 'complete');
  assert.equal(got.result.ttlMs, 0);
  assert.equal(got.result.cacheScope, 'private');

  const manifest = await modern.request('resources/read', { uri: 'skill://git-workflow/SKILL.md' });
  assert.deepEqual(manifest.result.contents, [
    { uri: 'skill://git-workflow/SKILL.md', mimeType: 'text/markdown', text: gitWorkflowMd }
  ]);
  const supporting = await modern.request('resources/read', {
    uri: 'skill://git-workflow/references/REVIEW.md'
  });
  assert.deepEqual(supporting.result.contents, [
    { uri: 'skill://git-workflow/references/REVIEW.md', mimeType: 'text/markdown', text: reviewMd }
  ]);
  const throughLink = await modern.request('resources/read', { uri: 'skill://linked/alias.md' });
  assert.equal(throughLink.result.contents[0].text, 'real notes\n');

  // Unknown skill, and everything left out of the catalog: -32602, never a file.
  for (const uri of [
    'skill://nope/SKILL.md',
    'skill://Bad_Name/SKILL.md',
    'skill://mismatch/SKILL.md',
    'skill://escaped/SKILL.md',
    'skill://locked/SKILL.md',
    'skill://from-plugin/SKILL.md',
    'skill://demo/from-plugin/SKILL.md'
  ]) {
    assert.equal((await modern.request('skills/get', { uri })).error.code, -32602, uri);
    assert.equal((await modern.request('resources/read', { uri })).error.code, -32602, uri);
  }
  for (const uri of [
    'skill://linked/secret.md',
    'skill://linked/outside-folder/secret.md',
    'skill://linked/../../outside/secret.md',
    'skill://git-workflow/.DS_Store'
  ]) {
    const refused = await modern.request('resources/read', { uri });
    assert.equal(refused.error.code, -32602, uri);
  }

  // Each skipped skill and each link left out is reported once on stderr; the server runs on.
  for (const reported of [
    /skills\/Bad_Name: the folder name must be/,
    /mismatch\/SKILL\.md: .*must match the last path segment/,
    /no-description\/SKILL\.md: .*"name" and "description"/,
    /skills\/escaped: is a link out of the agents folder/,
    /skills\/locked: locked\/private\.md cannot be read: .*\(skill skipped\)/,
    /skills\/linked\/secret\.md: is a link out of the skill folder/,
    /skills\/linked\/outside-folder: is a link out of the skill folder/
  ]) {
    assert.match(modern.stderr, reported);
  }
  assert.doesNotMatch(modern.stderr, /git-workflow|pdf-tools|not-a-skill|from-plugin/);
  const stderrLines = modern.stderr.trim().split('\n');
  assert.equal(new Set(stderrLines).size, stderrLines.length, modern.stderr);

  // The 7 tools still answer, and the hub learns who calls from the request envelope.
  const modernTools = await modern.request('tools/list');
  assert.deepEqual(modernTools.result.tools.map((tool) => tool.name).sort(), hubToolNames);
  const status = await modern.request('tools/call', { name: 'mcphub_status', arguments: { all: true } });
  assert.equal(status.result.isError, undefined);
  assert.equal(JSON.parse(status.result.content[0].text).settings.mode, 'discover');
  const savings = await modern.request('tools/call', { name: 'mcphub_savings', arguments: {} });
  assert.equal(JSON.parse(savings.result.content[0].text).client, 'claude-code');

  // A change in the folder is picked up without a restart, and announced to who listens.
  await modern.request('skills/list');
  modern.send({
    jsonrpc: '2.0',
    id: 'listen',
    method: 'subscriptions/listen',
    params: {
      notifications: { resourcesListChanged: true },
      _meta: {
        'io.modelcontextprotocol/protocolVersion': modernRevision,
        'io.modelcontextprotocol/clientInfo': { name: 'claude-code', version: '2.1.331' },
        'io.modelcontextprotocol/clientCapabilities': {}
      }
    }
  });
  await eventually(
    () => modern.notifications.some((m) => m.method === 'notifications/subscriptions/acknowledged'),
    'the subscription to be acknowledged'
  );
  await writeSkill(agents, 'skills', 'release-notes', {
    'SKILL.md': skillMarkdown('release-notes', 'Write release notes.')
  });
  await eventually(
    async () => skillNames(await modern.request('skills/list')).includes('release-notes'),
    'the new skill to be listed'
  );
  await eventually(
    () => modern.notifications.some((m) => m.method === 'notifications/resources/list_changed'),
    'resources/list_changed on the subscription'
  );
  // An edited file is served with its new digest, never with the old one.
  const editedReviewMd = '# Review\n\nThree approvals.\n';
  await writeFile(join(agents, 'skills', 'git-workflow', 'references', 'REVIEW.md'), editedReviewMd);
  await eventually(async () => {
    const entry = (await modern.request('skills/get', { uri: gitWorkflowEntry.uri })).result.skill;
    return entry.resources.some(
      (resource) =>
        resource.digest ===
        resourceEntry('skill://git-workflow/references/REVIEW.md', editedReviewMd).digest
    );
  }, 'the edited file to be published with its new digest');
  const editedRead = await modern.request('resources/read', {
    uri: 'skill://git-workflow/references/REVIEW.md'
  });
  assert.equal(editedRead.result.contents[0].text, editedReviewMd);
  await rm(join(agents, 'skills', 'release-notes'), { recursive: true });
  await eventually(
    async () => !skillNames(await modern.request('skills/list')).includes('release-notes'),
    'the removed skill to leave the list'
  );

  // -------------------------------------------------------------------------
  // Setting on, a client of revision 2025-11-25: initialize, the 7 tools, and the skills too.
  // -------------------------------------------------------------------------
  const legacy = open(RawConnection, clientEnv(agents));
  const initialized = await legacy.request('initialize', {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: { name: 'older-client', version: '1.0.0' }
  });
  assert.equal(initialized.result.protocolVersion, '2025-11-25');
  assert.deepEqual(initialized.result.serverInfo, { name: 'McpHub', version: '1.4.0' });
  assert.deepEqual(initialized.result.capabilities.extensions, {
    [skillsExtension]: { directoryRead: true }
  });
  legacy.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
  const legacyTools = await legacy.request('tools/list');
  assert.deepEqual(legacyTools.result.tools.map((tool) => tool.name).sort(), hubToolNames);
  const legacySavings = await legacy.request('tools/call', { name: 'mcphub_savings', arguments: {} });
  assert.equal(JSON.parse(legacySavings.result.content[0].text).client, 'older-client');
  const legacyListed = await legacy.request('skills/list', {});
  assert.deepEqual(skillNames(legacyListed), ['git-workflow', 'linked', 'pdf-tools']);
  // The cache fields belong to revision 2026-07-28 only.
  assert.equal(legacyListed.result.ttlMs, undefined);
  // On this revision a change is announced without a subscription: first the end of the first
  // read, then every change of the folder.
  await eventually(
    () => legacy.notifications.some((m) => m.method === 'notifications/resources/list_changed'),
    'resources/list_changed after the first read'
  );
  legacy.notifications.length = 0;
  await writeSkill(agents, 'vendor', 'changelog', {
    'SKILL.md': skillMarkdown('changelog', 'Keep a changelog.')
  });
  await eventually(
    () => legacy.notifications.some((m) => m.method === 'notifications/resources/list_changed'),
    'resources/list_changed on the 2025-11-25 connection'
  );
  assert.deepEqual(skillNames(await legacy.request('skills/list', {})), [
    'changelog',
    'git-workflow',
    'linked',
    'pdf-tools'
  ]);
  await rm(join(agents, 'vendor', 'changelog'), { recursive: true });

  // -------------------------------------------------------------------------
  // The SDK's own client, negotiating the revision: it verifies digests, sizes and frontmatter.
  // -------------------------------------------------------------------------
  const sdkClient = new Client(
    { name: 'sdk-host', version: '1.0.0' },
    { versionNegotiation: { mode: 'auto' } }
  );
  const sdkTarget = clientTarget(clientEntry);
  await sdkClient.connect(
    new StdioClientTransport({
      command: sdkTarget.command,
      args: sdkTarget.args,
      cwd: clientDirectory,
      env: { ...clientEnv(agents), ...sdkTarget.env },
      stderr: 'pipe'
    })
  );
  try {
    assert.equal(sdkClient.getProtocolEra(), 'modern');
    const sdkSkills = new SkillsClient(sdkClient);
    assert.equal(sdkSkills.supported, true);
    const listing = await sdkSkills.list();
    assert.deepEqual(
      listing.skills.map((skill) => skill.frontmatter.name),
      ['git-workflow', 'linked', 'pdf-tools']
    );
    const verified = await sdkSkills.read(listing.skills[0]);
    assert.equal(verified.text, gitWorkflowMd);
    const verifiedFile = await sdkSkills.read(listing.skills[0], 'references/REVIEW.md');
    assert.equal(verifiedFile.text, editedReviewMd);
    const { tools } = await sdkClient.listTools();
    assert.deepEqual(tools.map((tool) => tool.name).sort(), hubToolNames);
    const sdkSavings = await sdkClient.callTool({ name: 'mcphub_savings', arguments: {} });
    assert.equal(JSON.parse(sdkSavings.content[0].text).client, 'sdk-host');
  } finally {
    await sdkClient.close();
  }

  // -------------------------------------------------------------------------
  // Setting off (the default): no capability, no skills method, nothing new on the wire.
  // -------------------------------------------------------------------------
  const offCases = [
    { settings: { mode: 'discover' }, env: clientEnv(agents) },
    { settings: { agents: { serveSkills: false } }, env: clientEnv(agents) },
    { settings: { agents: { serveSkills: true } }, env: clientEnv(agents, { MCPHUB_SERVE_SKILLS: '0' }) },
    // No config.json at all: a fresh installation.
    { settings: undefined, env: clientEnv(agents) }
  ];
  for (const { settings, env } of offCases) {
    if (settings) await writeHubConfig(settings);
    else await rm(hubConfigPath);
    const off = open(RawConnection, env);
    const offInitialized = await off.request('initialize', {
      protocolVersion: '2025-11-25',
      capabilities: {},
      clientInfo: { name: 'older-client', version: '1.0.0' }
    });
    assert.equal(offInitialized.result.protocolVersion, '2025-11-25');
    assert.deepEqual(offInitialized.result.capabilities, { tools: { listChanged: true } });
    off.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
    assert.equal((await off.request('skills/list', {})).error.code, -32601);
    assert.equal(
      (await off.request('skills/get', { uri: gitWorkflowEntry.uri })).error.code,
      -32601
    );
    assert.equal(
      (await off.request('resources/read', { uri: gitWorkflowEntry.uri })).error.code,
      -32601
    );
    const offTools = await off.request('tools/list');
    assert.deepEqual(offTools.result.tools.map((tool) => tool.name).sort(), hubToolNames);
    const offStatus = await off.request('tools/call', { name: 'mcphub_status', arguments: {} });
    assert.equal(offStatus.result.isError, undefined);
    assert.equal(off.stderr, '');
    off.close();
  }
  // Without the setting the client does not speak revision 2026-07-28 at all.
  const offModern = open(ModernConnection, clientEnv(agents));
  const offDiscover = await offModern.request('server/discover');
  assert.equal(offDiscover.error.code, -32601);
  offModern.close();
  // The setting off, the environment variable on: served.
  const forced = open(ModernConnection, clientEnv(agents, { MCPHUB_SERVE_SKILLS: '1' }));
  assert.deepEqual(skillNames(await forced.request('skills/list')), [
    'git-workflow',
    'linked',
    'pdf-tools'
  ]);
  forced.close();
  // A config that cannot be used is said on stderr, never taken for "off" in silence.
  const brokenConfigs = [
    ['{ "settings": ', /skills: not served, .*config\.json is not valid JSON/],
    [
      JSON.stringify({ settings: { agents: { serveSkills: 'yes' } } }),
      /skills: not served, settings\.agents\.serveSkills in .*config\.json must be true or false/
    ]
  ];
  for (const [text, reported] of brokenConfigs) {
    await writeFile(hubConfigPath, text);
    const broken = open(RawConnection, clientEnv(agents));
    const brokenInitialized = await broken.request('initialize', {
      protocolVersion: '2025-11-25',
      capabilities: {},
      clientInfo: { name: 'older-client', version: '1.0.0' }
    });
    assert.deepEqual(brokenInitialized.result.capabilities, { tools: { listChanged: true } });
    assert.match(broken.stderr, reported);
    broken.close();
  }

  // -------------------------------------------------------------------------
  // The setting costs nothing at startup: no request to the daemon, even one that never answers.
  // -------------------------------------------------------------------------
  const muteEnv = { MCPHUB_DAEMON_URL: `http://127.0.0.1:${muteDaemon.address().port}` };
  for (const serveSkills of [false, true]) {
    await writeHubConfig({ agents: { serveSkills } });
    const quick = open(RawConnection, clientEnv(agents, muteEnv));
    const quickInitialized = await quick.request('initialize', {
      protocolVersion: '2025-11-25',
      capabilities: {},
      clientInfo: { name: 'older-client', version: '1.0.0' }
    });
    const initializeMs = performance.now() - quick.startedAt;
    assert.equal(Boolean(quickInitialized.result.capabilities.extensions), serveSkills);
    // Waiting for the mute daemon would take 1 500 ms, its probe timeout.
    assert.ok(
      initializeMs < 1_000,
      `initialize answered in ${Math.round(initializeMs)} ms with serveSkills ${serveSkills}`
    );
    quick.close();
  }
  await writeHubConfig({ agents: { serveSkills: true } });

  // -------------------------------------------------------------------------
  // Hard limits: a skill over 512 files or 16 MiB is not served, and its files are not opened.
  // -------------------------------------------------------------------------
  const heavy = join(sandbox, 'agents-heavy');
  await writeSkill(heavy, 'skills', 'light', { 'SKILL.md': skillMarkdown('light', 'Fits.') });
  const manyFiles = (count) =>
    Object.fromEntries(
      Array.from({ length: count }, (_, index) => [`notes/${index}.md`, `note ${index}\n`])
    );
  await writeSkill(heavy, 'skills', 'at-the-limit', {
    'SKILL.md': skillMarkdown('at-the-limit', 'Exactly 512 files.'),
    ...manyFiles(511)
  });
  await writeSkill(heavy, 'skills', 'too-many', {
    'SKILL.md': skillMarkdown('too-many', '513 files.'),
    ...manyFiles(512)
  });
  await writeSkill(heavy, 'skills', 'too-heavy', {
    'SKILL.md': skillMarkdown('too-heavy', 'Over 16 MiB.'),
    'half-a.bin': Buffer.alloc(8 * 1024 * 1024),
    'half-b.bin': Buffer.alloc(8 * 1024 * 1024)
  });
  // Unreadable and oversized: it is weighed by its size alone, so nothing tries to open it.
  const huge = await writeSkill(heavy, 'vendor', 'huge-file', {
    'SKILL.md': skillMarkdown('huge-file', 'One file over the limit.'),
    'video.bin': Buffer.alloc(17 * 1024 * 1024)
  });
  await chmod(join(huge, 'video.bin'), 0o000);
  const weighed = open(ModernConnection, clientEnv(heavy));
  const weighedTools = weighed.request('tools/list');
  const weighedList = weighed.request('skills/list');
  assert.deepEqual((await weighedTools).result.tools.map((tool) => tool.name).sort(), hubToolNames);
  assert.ok(performance.now() - weighed.startedAt < 1_000, 'tools/list does not wait for skills');
  assert.deepEqual(skillNames(await weighedList), ['at-the-limit', 'light']);
  assert.equal((await weighedList).result.skills[0].resources.length, 512);
  for (const reported of [
    /skills: skills\/too-many: has more than 512 files \(skill skipped\)/,
    /skills: skills\/too-heavy: weighs more than 16 MiB \(skill skipped\)/,
    /skills: vendor\/huge-file: weighs more than 16 MiB \(skill skipped\)/
  ]) {
    assert.match(weighed.stderr, reported);
  }
  assert.doesNotMatch(weighed.stderr, /cannot be read|EACCES/);
  for (const uri of ['skill://too-heavy/half-a.bin', 'skill://huge-file/SKILL.md']) {
    assert.equal((await weighed.request('resources/read', { uri })).error.code, -32602, uri);
  }
  // A skill that grows past the limit leaves the catalog; the tools answer meanwhile.
  await writeFile(join(heavy, 'skills', 'light', 'grown.bin'), Buffer.alloc(17 * 1024 * 1024));
  await eventually(
    async () => !skillNames(await weighed.request('skills/list')).includes('light'),
    'the skill grown past 16 MiB to leave the list'
  );
  const toolsSentAt = performance.now();
  await weighed.request('tools/list');
  assert.ok(performance.now() - toolsSentAt < 1_000);
  weighed.close();

  // -------------------------------------------------------------------------
  // What the engine stores next to a third-party skill is not part of the skill.
  // -------------------------------------------------------------------------
  const tracked = join(sandbox, 'agents-tracked');
  const trackedMd = skillMarkdown('tracked', 'Installed from a repository.');
  const sourceJson = JSON.stringify({
    repo: 'https://someone:ghp_notARealToken@github.com/example/skills.git',
    commit: '0123456789abcdef',
    path: 'skills/tracked'
  });
  const trackedDirectory = await writeSkill(tracked, 'vendor', 'tracked', {
    'SKILL.md': trackedMd,
    'skill.source.json': sourceJson,
    // Only the engine's own file, at the root of the skill, is left out.
    'examples/skill.source.json': '{"an":"example"}'
  });
  await symlink(join(trackedDirectory, 'skill.source.json'), join(trackedDirectory, 'alias.json'));
  const provenance = open(ModernConnection, clientEnv(tracked));
  const trackedList = await provenance.request('skills/list');
  assert.deepEqual(trackedList.result.skills, [
    {
      uri: 'skill://tracked/SKILL.md',
      frontmatter: { name: 'tracked', description: 'Installed from a repository.' },
      resources: [
        resourceEntry('skill://tracked/SKILL.md', trackedMd),
        resourceEntry('skill://tracked/examples/skill.source.json', '{"an":"example"}')
      ]
    }
  ]);
  for (const uri of ['skill://tracked/skill.source.json', 'skill://tracked/alias.json']) {
    assert.equal((await provenance.request('resources/read', { uri })).error.code, -32602, uri);
  }
  const trackedRoot = await provenance.request('resources/directory/read', { uri: 'skill://tracked' });
  assert.deepEqual(trackedRoot.result.resources.map((resource) => resource.name).sort(), [
    'SKILL.md',
    'examples'
  ]);
  const trackedResources = await provenance.request('resources/list');
  assert.doesNotMatch(
    JSON.stringify([trackedList, trackedRoot, trackedResources]) + provenance.stderr,
    /ghp_notARealToken|someone:|"skill:\/\/tracked\/skill\.source\.json"|alias\.json/
  );
  provenance.close();

  // -------------------------------------------------------------------------
  // A slow first read: the server starts at once, a skills/list sent before the end waits for
  // it, and the change is announced. The disk is slowed down from outside the client.
  // -------------------------------------------------------------------------
  const slow = join(sandbox, 'agents-slow');
  for (const name of ['slow-a', 'slow-b', 'slow-c', 'slow-d']) {
    await writeSkill(slow, 'skills', name, {
      'SKILL.md': skillMarkdown(name, `Skill ${name}.`),
      'guide.md': `Guide of ${name}.\n`
    });
  }
  const slowEnv = clientEnv(slow, {
    NODE_OPTIONS: `--import=${new URL('test-fixtures/slow-skill-files.mjs', import.meta.url).href}`,
    MCPHUB_TEST_SLOW_PATH: 'agents-slow',
    MCPHUB_TEST_SLOW_MS: '300'
  });
  const patient = open(RawConnection, slowEnv);
  const patientInitialized = await patient.request('initialize', {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: { name: 'older-client', version: '1.0.0' }
  });
  assert.ok(patientInitialized.result.capabilities.extensions[skillsExtension]);
  patient.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
  const patientList = patient.request('skills/list', {});
  const patientListSentAt = performance.now();
  const patientTools = await patient.request('tools/list');
  // The tools answer while the skills are still being read: 8 files, 300 ms each.
  assert.equal(patientTools.result.tools.length, hubToolNames.length);
  assert.ok(performance.now() - patient.startedAt < 1_500, 'the server did not wait for the skills');
  assert.deepEqual(skillNames(await patientList), ['slow-a', 'slow-b', 'slow-c', 'slow-d']);
  if (!nativeBinary) {
    assert.ok(performance.now() - patientListSentAt > 1_500, 'skills/list waited for the first read');
  }
  await eventually(
    () => patient.notifications.some((m) => m.method === 'notifications/resources/list_changed'),
    'resources/list_changed once the slow read is over'
  );
  assert.equal(patient.stderr, '');
  patient.close();

  // -------------------------------------------------------------------------
  // The limit: 100 skills at most, yours before third-party ones, alphabetical order.
  // -------------------------------------------------------------------------
  const crowded = join(sandbox, 'agents-crowded');
  const ownNames = Array.from({ length: 96 }, (_, index) => `own-${String(index).padStart(3, '0')}`);
  const vendorNames = Array.from({ length: 7 }, (_, index) => `vendor-${index}`);
  for (const name of ownNames) {
    await writeSkill(crowded, 'skills', name, {
      'SKILL.md': skillMarkdown(name, `Skill ${name}.`),
      'references/guide.md': `Guide of ${name}.\n`
    });
  }
  for (const name of vendorNames) {
    await writeSkill(crowded, 'vendor', name, { 'SKILL.md': skillMarkdown(name, `Skill ${name}.`) });
  }
  // Invalid skills do not take a place among the 100.
  await writeSkill(crowded, 'skills', 'aaa-invalid', { 'SKILL.md': skillMarkdown('zzz', 'x') });
  await writeSkill(crowded, 'skills', 'AAA', { 'SKILL.md': skillMarkdown('AAA', 'x') });
  const limited = open(ModernConnection, clientEnv(crowded));
  const limitedDiscover = await limited.request('server/discover');
  const startupMs = performance.now() - limited.startedAt;
  assert.ok(limitedDiscover.result.capabilities.extensions[skillsExtension]);
  assert.ok(startupMs < 3_000, `started in ${Math.round(startupMs)} ms with 105 skill folders`);
  const limitedList = await limited.request('skills/list');
  assert.equal(limitedList.result.nextCursor, undefined);
  assert.deepEqual(skillNames(limitedList), [...ownNames, ...vendorNames.slice(0, 4)]);
  assert.match(
    limited.stderr,
    /skills: limit: only 100 skills are served, .*left out: vendor-4, vendor-5, vendor-6\n/
  );
  assert.match(limited.stderr, /aaa-invalid\/SKILL\.md: .*\(skill skipped\)/);
  assert.match(limited.stderr, /skills\/AAA: the folder name must be/);
  // A skill left out is not served at all.
  const leftOut = await limited.request('skills/get', { uri: 'skill://vendor-4/SKILL.md' });
  assert.equal(leftOut.error.code, -32602);
  // One of yours added later takes the place of a third-party one.
  await writeSkill(crowded, 'skills', 'own-zzz', { 'SKILL.md': skillMarkdown('own-zzz', 'Late.') });
  await eventually(
    async () => skillNames(await limited.request('skills/list')).includes('own-zzz'),
    'the late skill to be listed'
  );
  assert.deepEqual(skillNames(await limited.request('skills/list')), [
    ...ownNames,
    'own-zzz',
    ...vendorNames.slice(0, 3)
  ]);
  assert.match(limited.stderr, /left out: vendor-3, vendor-4, vendor-5, vendor-6\n/);

  // No agents folder at all: the capability is declared, the list is empty.
  const empty = open(ModernConnection, clientEnv(join(sandbox, 'missing')));
  assert.deepEqual((await empty.request('skills/list')).result.skills, []);
  const emptyTools = await empty.request('tools/list');
  assert.equal(emptyTools.result.tools.length, hubToolNames.length);
  // A folder created afterwards is found without a file watcher to rely on.
  await writeSkill(join(sandbox, 'missing'), 'skills', 'late', {
    'SKILL.md': skillMarkdown('late', 'Created after the client started.')
  });
  await eventually(
    async () => skillNames(await empty.request('skills/list')).includes('late'),
    'the skill of a folder created after startup'
  );

  // -------------------------------------------------------------------------
  // Where the agents folder is, without MCPHUB_AGENTS_DIR: the hub folder first, the former
  // ~/.MemoryPilot/agents only while it is the only one, the hub folder for a new install.
  // -------------------------------------------------------------------------
  async function located(name, { hub, legacy }) {
    const home = join(sandbox, `home-${name}`);
    const hubDirectory = join(home, 'hub');
    await mkdir(hubDirectory, { recursive: true });
    await writeFile(join(hubDirectory, 'auth-token'), token);
    await writeFile(join(hubDirectory, 'schema-cache.json'), JSON.stringify({ servers: {} }));
    await writeFile(
      join(hubDirectory, 'config.json'),
      JSON.stringify({ mcpServers: {}, settings: { agents: { serveSkills: true } } })
    );
    if (hub) {
      await writeSkill(join(hubDirectory, 'agents'), 'skills', 'in-hub', {
        'SKILL.md': skillMarkdown('in-hub', 'Lives in the hub folder.')
      });
    }
    if (legacy) {
      await writeSkill(join(home, '.MemoryPilot', 'agents'), 'skills', 'in-memorypilot', {
        'SKILL.md': skillMarkdown('in-memorypilot', 'Lives in the former folder.')
      });
    }
    const env = clientEnv('', { HOME: home, MCPHUB_HOME: hubDirectory });
    delete env.MCPHUB_AGENTS_DIR;
    return { home, hubDirectory, env };
  }
  const namesServed = async (env) =>
    skillNames(await open(ModernConnection, env).request('skills/list'));

  const both = await located('both', { hub: true, legacy: true });
  assert.deepEqual(await namesServed(both.env), ['in-hub']);
  // MCPHUB_AGENTS_DIR wins over both.
  const elsewhere = join(both.home, 'elsewhere');
  await writeSkill(elsewhere, 'skills', 'in-custom', {
    'SKILL.md': skillMarkdown('in-custom', 'Lives where the variable says.')
  });
  assert.deepEqual(await namesServed({ ...both.env, MCPHUB_AGENTS_DIR: elsewhere }), ['in-custom']);
  const legacyOnly = await located('legacy', { hub: false, legacy: true });
  assert.deepEqual(await namesServed(legacyOnly.env), ['in-memorypilot']);
  // Neither exists: a new install, whose folder will be the hub's.
  const neither = await located('neither', { hub: false, legacy: false });
  const fresh = open(ModernConnection, neither.env);
  assert.deepEqual(skillNames(await fresh.request('skills/list')), []);
  await writeSkill(join(neither.hubDirectory, 'agents'), 'skills', 'first', {
    'SKILL.md': skillMarkdown('first', 'A new install keeps its skills in the hub folder.')
  });
  await eventually(
    async () => skillNames(await fresh.request('skills/list')).includes('first'),
    'the skill of a new install, in the hub folder'
  );

  // -------------------------------------------------------------------------
  // The skills announced in a tool description, on the wire, in both revisions: only to an app
  // that does not read them on disk. A connected tool gets tools/list byte for byte as without
  // any skill.
  // -------------------------------------------------------------------------
  const announced = join(sandbox, 'agents-announced');
  await writeSkill(announced, 'skills', 'deploy', { 'SKILL.md': skillMarkdown('deploy', 'Ships the site.') });
  await writeSkill(announced, 'plugins/demo/skills', 'demo', { 'SKILL.md': skillMarkdown('demo', 'A demo.') });
  await writeFile(join(announced, '.manifest.json'), JSON.stringify({ tools: ['claude', 'cursor'] }));
  const note =
    ' Also serves the user\'s agent skills (playbooks, how-tos) this app does not load: server "mcphub", tool "skills_list" lists them, tool "skill_read" with arguments {"name":"<skill>"} reads one before a task it covers.';
  // The raw line of the tools/list answer, as the app receives it.
  async function toolsOnTheWire(agentsDirectory, appName, modern, extra) {
    const connection = open(modern ? ModernConnection : RawConnection, clientEnv(agentsDirectory, extra));
    if (modern) {
      connection.appName = appName;
    } else {
      await connection.request('initialize', {
        protocolVersion: '2025-11-25',
        capabilities: {},
        clientInfo: { name: appName, version: '1.0.0' }
      });
      connection.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
    }
    const listed = await connection.request('tools/list');
    connection.close();
    return JSON.stringify(listed.result.tools);
  }
  for (const extra of [{}, { MCPHUB_SERVE_SKILLS: '0' }]) {
    for (const modern of [false, true]) {
      const plain = await toolsOnTheWire(join(sandbox, 'agents-none'), 'claude-ai', modern, extra);
      assert.doesNotMatch(plain, /skill/i);
      for (const appName of ['claude-code', 'cursor', 'cursor-vscode']) {
        assert.equal(await toolsOnTheWire(announced, appName, modern, extra), plain, appName);
      }
      const withNote = JSON.stringify(
        JSON.parse(plain).map((tool) =>
          tool.name === 'mcphub_call' ? { ...tool, description: `${tool.description}${note}` } : tool
        )
      );
      assert.notEqual(withNote, plain);
      for (const appName of ['claude-ai', 'some-new-app', 'codex-mcp-client']) {
        assert.equal(await toolsOnTheWire(announced, appName, modern, extra), withNote, appName);
      }
    }
  }

  // -------------------------------------------------------------------------
  // Skills a server ships ("serveSkills": true in its entry), relayed with yours off: the one
  // whose bytes match its server's digest is served, the tampered one is left out.
  // -------------------------------------------------------------------------
  await writeHubConfig(
    { mode: 'discover', agents: { serveSkills: false } },
    { docs: { command: 'docs-server', serveSkills: true } }
  );
  const relayed = open(ModernConnection, clientEnv(agents));
  const relayedList = await relayed.request('skills/list');
  assert.deepEqual(skillNames(relayedList), ['fill-forms'], relayed.stderr);
  const guide = await relayed.request('resources/read', { uri: 'skill://fill-forms/guide/FIELDS.md' });
  assert.equal(guide.result.contents[0].text, shippedGuideMd);
  assert.match(relayed.stderr, /docs:skill:\/\/tampered\/SKILL\.md: .*does not match the digest and size its server announced \(skill skipped\)/);
  relayed.close();
  await writeHubConfig({ mode: 'discover', agents: { serveSkills: true } });

  process.stdout.write('skills over MCP tests: ok\n');
} finally {
  for (const connection of connections) connection.close();
  daemon.close();
  muteDaemon.close();
  await rm(sandbox, { recursive: true, force: true });
}
