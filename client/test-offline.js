// Offline tests: the McpHub client against a fake McpHub daemon (SSE), no real servers,
// no user files. Run with `npm run test:offline`.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { Client } from '@modelcontextprotocol/client';
import { StdioClientTransport } from '@modelcontextprotocol/client/stdio';
import { clientTarget } from './test-target.js';

const testClient = clientTarget();
import { McpServer } from '@modelcontextprotocol/server';
import { SSEServerTransport } from '@modelcontextprotocol/server-legacy/sse';
import { z } from 'zod';


const token = 'mcphub_test_token';
const received = [];
const runs = [];
// A daemon that predates script policies does not declare `policy` on mcphub_run.
let declareRunPolicy = true;
// A daemon that predates tenants does not declare `_mcphub_context` on mcphub_call.
let declareTenantContext = true;
// A daemon that predates refused arguments does not list `refused_args` in that policy.
let declareRefusedArgs = true;
// Servers the hub does not have: 'result' answers like a tool error, 'throw' like a protocol error.
const unknownServers = new Map();
// What an app that does not read the skills on disk is told, word for word what the daemon
// tells a client connected to it directly (notice in src/agents/skills.rs).
const skillsNoticeLine =
  'The user has 3 agent skills (playbooks) this app does not load by itself. List them: mcphub_call server "mcphub", tool "skills_list". Before a task one of them covers, read it: tool "skill_read", arguments {"name":"<skill>"}.';

// The arguments of db/read_row as the schema cache holds them, with what a server writes around
// them, and those of a tool with nested fields, as the daemon joins them to a refused call.
const readRowSchema = {
  $schema: 'http://json-schema.org/draft-07/schema#',
  type: 'object',
  additionalProperties: false,
  properties: {
    id: { type: 'integer', description: 'Row number.', minimum: -9007199254740991, maximum: 9007199254740991 },
    columns: { type: 'array', items: { type: 'string', title: 'Column' }, default: [] }
  },
  required: ['id']
};
const actSchema = {
  type: 'object',
  properties: {
    actions: {
      type: 'array',
      description: 'Steps, in order.',
      items: {
        type: 'object',
        properties: {
          do: { type: 'string', enum: ['click', 'fill'], description: 'What to do.' },
          title: { type: 'string', description: 'A field named like a schema keyword.' }
        },
        required: ['do']
      }
    },
    snapshot: { type: 'boolean', title: 'Snapshot' }
  },
  required: ['actions']
};
const refusedArgument = {
  code: -32602,
  message: "Unknown argument 'steps' for db/act: nothing was executed. Accepted arguments: actions, snapshot.",
  data: { server: 'db', tool: 'act', unknown_arguments: ['steps'], inputSchema: actSchema }
};
const invalidRowId =
  'MCP error -32602: Input validation error: Invalid arguments for tool read_row: Invalid input: expected number, received string at id';

function fakeHub() {
  const hub = new McpServer({ name: 'fake-hub', version: '1.0.0' });
  hub.registerTool(
    'mcphub_call',
    {
      inputSchema: z.object({
        server: z.string(),
        tool: z.string(),
        arguments: z.record(z.string(), z.unknown()).optional(),
        bypass_cache: z.boolean().optional(),
        confirmation_token: z.string().optional(),
        ...(declareTenantContext ? { _mcphub_context: z.record(z.string(), z.unknown()).optional() } : {})
      })
    },
    async (args) => {
      received.push(args);
      if (args.server === 'mcphub' && args.tool === 'skill_read') {
        const content = `# Deploy\n${'step '.repeat(600)}`;
        return { content: [{ type: 'text', text: JSON.stringify({ name: args.arguments.name, origin: 'perso', content, files: [] }) }] };
      }
      if (unknownServers.get(args.server) === 'throw') throw new Error(`Unknown server: ${args.server}`);
      if (unknownServers.has(args.server)) {
        return { content: [{ type: 'text', text: `Unknown server: ${args.server}` }], isError: true };
      }
      if (args.tool === 'send_email') return new Promise(() => {});
      // The daemon refuses an argument the tool does not declare: sent as a JSON-RPC error.
      if (args.tool === 'act' && 'steps' in (args.arguments ?? {})) {
        return { content: [], _meta: { jsonRpcError: refusedArgument } };
      }
      // A daemon that writes signatures joins one to the refusal.
      if (args.tool === 'act_signed' && 'steps' in (args.arguments ?? {})) {
        const signature = args.arguments.signature;
        return { content: [], _meta: { jsonRpcError: { ...refusedArgument, data: { inputSchema: actSchema, signature } } } };
      }
      if (args.tool === 'huge' && 'steps' in (args.arguments ?? {})) {
        const inputSchema = args.arguments.steps;
        return { content: [], _meta: { jsonRpcError: { ...refusedArgument, data: { inputSchema } } } };
      }
      // The server itself refuses a value: a tool error, with nothing joined by the daemon.
      if (args.tool.toLowerCase() === 'read_row' && typeof args.arguments?.id === 'string') {
        return { content: [{ type: 'text', text: invalidRowId }], isError: true };
      }
      if (args.tool === 'failing_report') {
        return { content: [{ type: 'text', text: 'upstream answered HTTP 500' }], isError: true };
      }
      if (args.tool === 'slow_report') {
        await new Promise((resolve) => setTimeout(resolve, 600));
        return { content: [{ type: 'text', text: 'report ready' }] };
      }
      if (args.tool === 'slow_failure') {
        await new Promise((resolve) => setTimeout(resolve, 400));
        throw new Error('report generation failed');
      }
      if (args.tool === 'recall' && args.arguments?.episodes_only) {
        return { content: [{ type: 'text', text: JSON.stringify({ episodes: [{ id: 'ep-1' }] }) }] };
      }
      if (args.tool === 'delete_row' && !args.confirmation_token) {
        return {
          content: [{ type: 'text', text: 'CONFIRMATION REQUISE' }],
          isError: false,
          _meta: { mcphub: { status: 'confirmation_required', confirmation_token: 'tok-1' } }
        };
      }
      if (args.tool === 'list_rows') {
        const rows = [
          { id: 1, name: 'alpha', deleted_at: null, note: '' },
          { id: 2, name: 'beta', deleted_at: null, note: 'kept' },
          { id: 3, name: 'gamma', deleted_at: null, note: '' }
        ];
        return { content: [{ type: 'text', text: JSON.stringify({ rows, cursor: null, tags: [] }, null, 2) }] };
      }
      if (args.tool === 'structured_rows') {
        const rows = [
          { id: 1, name: 'alpha', note: null },
          { id: 2, name: 'beta', note: null }
        ];
        return { content: [{ type: 'text', text: JSON.stringify({ rows }) }], structuredContent: { rows } };
      }
      if (args.tool === 'structured_only') {
        const rows = [
          { id: 1, name: 'alpha', note: null },
          { id: 2, name: 'beta', note: null }
        ];
        return { content: [], structuredContent: { rows } };
      }
      if (args.tool === 'big_text') {
        return { content: [{ type: 'text', text: `${'a'.repeat(1500)}${'b'.repeat(1500)}` }] };
      }
      if (args.tool === 'fixed_text') {
        return { content: [{ type: 'text', text: String(args.arguments.text) }] };
      }
      if (args.tool === 'big_id') {
        return { content: [{ type: 'text', text: '{"id": 12345678901234567890, "note": null}' }] };
      }
      return { content: [{ type: 'text', text: `done ${args.tool}` }] };
    }
  );
  // A search answers with tools and with the servers that fit the task, whatever the project.
  hub.registerTool('mcphub_search', { inputSchema: z.looseObject({ query: z.string() }) }, async (args) => ({
    content: [
      {
        type: 'text',
        text: JSON.stringify({
          query: args.query,
          results: ['db', 'mail', 'acme-crm'].map((server) => ({ server, tool: 'read_row', description: 'Reads a row' })),
          servers: [
            { server: 'mail', intent: 'Mailboxes: read and send', all_tools: ['read_row', 'send_email'] },
            { server: 'acme-crm', intent: 'Customers and deals', all_tools: ['read_row'] },
            { server: 'db', all_tools: ['act', 'read_row'] }
          ]
        })
      }
    ]
  }));
  hub.registerTool(
    'mcphub_run',
    {
      inputSchema: z.object({
        code: z.string(),
        timeout_secs: z.number().optional(),
        ...(declareRunPolicy
          ? {
              policy: declareRefusedArgs
                ? z.looseObject({ refused_args: z.unknown().optional() }).optional()
                : z.record(z.string(), z.unknown()).optional()
            }
          : {})
      })
    },
    async (args) => {
      runs.push(args);
      const payload = { calls: 2, duration_ms: 5, logs: [], result: 42, ...(args.policy ? { policy: 'enforced' } : {}) };
      return { content: [{ type: 'text', text: JSON.stringify(payload) }] };
    }
  );
  return hub;
}

const transports = new Map();
let daemonUp = true;
const http = createServer(async (req, res) => {
  if (req.headers.authorization !== `Bearer ${token}`) {
    res.writeHead(401).end();
    return;
  }
  const url = new URL(req.url, 'http://127.0.0.1');
  if (!daemonUp) {
    res.writeHead(503).end();
    return;
  }
  if (url.pathname === '/api/servers') {
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(
      JSON.stringify({
        servers: [
          { name: 'db', status: 'cached', tools: 2, error: '' },
          { name: 'archive', disabled: true, status: 'uncached', tools: 0, error: '' }
        ],
        settings: { preload: 'none' },
        totalTools: 2,
        cacheExists: true
      })
    );
  } else if (url.pathname === '/sse') {
    const transport = new SSEServerTransport('/message', res);
    // The daemon answers a call it refuses with a JSON-RPC error that carries data. McpServer
    // only makes tool results: a result marked for it leaves as that error.
    const send = transport.send.bind(transport);
    transport.send = (message, options) => {
      const error = message.result?._meta?.jsonRpcError;
      return send(error ? { jsonrpc: '2.0', id: message.id, error } : message, options);
    };
    transports.set(transport.sessionId, transport);
    await fakeHub().connect(transport);
  } else if (url.pathname === '/message') {
    const transport = transports.get(url.searchParams.get('sessionId'));
    if (!transport) {
      res.writeHead(404).end();
      return;
    }
    await transport.handlePostMessage(req, res);
  } else {
    res.writeHead(404).end();
  }
});
await new Promise((resolve) => http.listen(0, '127.0.0.1', resolve));
const port = http.address().port;

const home = await mkdtemp(join(tmpdir(), 'mcphub-offline-'));
await writeFile(join(home, 'auth-token'), token);
await mkdir(join(home, 'memorypilot'));
const clientEnv = {
  MCPHUB_HOME: home,
  MCPHUB_DAEMON_URL: `http://127.0.0.1:${port}`,
  MEMORYPILOT_DB: join(home, 'memorypilot', 'memory.db')
};
const acme = join(home, 'acme');
await writeFile(
  join(home, 'projects.json'),
  JSON.stringify({
    projects: {
      acme: {
        workspaces: [acme],
        aliases: { supabaseProjectId: 'ref-acme' },
        allowedServers: ['db', 'supabase'],
        ownedServers: ['acme-crm']
      },
      open: {
        workspaces: [join(home, 'open')],
        aliases: { supabaseProjectId: 'ref-open' },
        allowedServers: ['*']
      },
      beta: {
        workspaces: [join(home, 'beta')],
        aliases: {},
        tenant: 'beta',
        // allowedServers "*" never widens a tenant's perimeter.
        allowedServers: ['*'],
        credentials: { supabase: { SUPABASE_ACCESS_TOKEN: 'vault:beta/SUPABASE_ACCESS_TOKEN' } },
        sharedServers: ['context7']
      },
      // Neither workspaces nor aliases: chosen by name only, never a crash.
      bare: {
        allowedServers: ['supabase']
      },
      // Any server can pin any argument, next to the three alias shortcuts.
      pinned: {
        workspaces: [join(home, 'pinned')],
        aliases: { appStoreAppId: '1234567890', cloudflareProject: 'pinned-web' },
        allowedServers: ['*'],
        pinnedArgs: {
          weather: { region: 'eu', units: 2 },
          'Task-Board': { board_id: 'b-1' }
        }
      }
    }
  })
);
// An agents folder with a personal skill, a vendored one (and one shadowed by the personal skill
// of the same name) and a plugin skill; Claude Code is the only connected tool.
for (const skill of ['skills/deploy', 'vendor/deploy', 'vendor/audit', 'plugins/kit/skills/polish']) {
  await mkdir(join(home, 'agents', skill), { recursive: true });
  await writeFile(join(home, 'agents', skill, 'SKILL.md'), '---\nname: x\ndescription: y\n---\n');
}
await mkdir(join(home, 'agents', 'skills', 'draft'));
await writeFile(join(home, 'agents', '.manifest.json'), JSON.stringify({ tools: ['claude'] }));
await writeFile(
  join(home, 'schema-cache.json'),
  JSON.stringify({
    servers: { db: [{ name: 'read_row', description: 'Read one row.', inputSchema: readRowSchema }] }
  })
);

const client = new Client({ name: 'mcphub-offline-test', version: '1.0.0' });
await client.connect(
  new StdioClientTransport({
    command: testClient.command,
    args: testClient.args,
    cwd: new URL('.', import.meta.url).pathname,
    env: {
      ...process.env,
      ...testClient.env,
      ...clientEnv,
      MCPHUB_CALL_TIMEOUT_MS: '1500'
    },
    stderr: 'pipe'
  })
);

function text(result) {
  return result.content[0].text;
}

try {
  // A mutation whose answer never comes is reported as unknown, never replayed.
  const lost = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mail', tool: 'send_email', arguments: { to: 'a@example.com' } }
  });
  assert.equal(lost.isError, true);
  assert.match(text(lost), /\[issue inconnue\]/);
  assert.equal(lost._meta?.mcphub?.status, 'unknown_outcome');
  assert.equal(received.filter((call) => call.tool === 'send_email').length, 1);

  // A confirmation request is not a success in a batch.
  const batch = await client.callTool({
    name: 'mcphub_batch',
    arguments: {
      calls: [
        { id: 'a', server: 'db', tool: 'delete_row', arguments: { id: 1 } },
        { id: 'b', server: 'db', tool: 'read_row', arguments: { id: 1 } }
      ]
    }
  });
  const results = JSON.parse(text(batch)).results;
  const confirm = results.find((item) => item.id === 'a');
  assert.equal(confirm.ok, false);
  assert.equal(confirm.status, 'confirmation_required');
  assert.equal(confirm.confirmation_token, 'tok-1');
  assert.deepEqual(
    results.find((item) => item.id === 'b'),
    { id: 'b', ok: true, status: 'ok', result: 'done read_row' }
  );

  // The confirmation token reaches the hub.
  const confirmed = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'db', tool: 'delete_row', arguments: { id: 1 }, confirmation_token: 'tok-1' }
  });
  assert.equal(text(confirmed), 'done delete_row');
  assert.equal(received.at(-1).confirmation_token, 'tok-1');

  // A JSON result loses its null and empty-string fields and its indentation; empty arrays stay.
  const call = (tool, extra = {}) => ({
    name: 'mcphub_call',
    arguments: { server: 'db', tool, arguments: {}, ...extra }
  });
  const pruned = await client.callTool(call('list_rows'));
  assert.equal(
    text(pruned),
    '{"rows":[{"id":1,"name":"alpha"},{"id":2,"name":"beta","note":"kept"},{"id":3,"name":"gamma"}],"tags":[]}'
  );
  assert.equal(pruned.content.length, 1);

  // fields and max_rows shape the rows; the cut is announced apart from the JSON.
  const shaped = await client.callTool(call('list_rows', { fields: ['id'], max_rows: 2 }));
  assert.equal(text(shaped), '{"rows":[{"id":1},{"id":2}],"tags":[]}');
  assert.equal(shaped.content[1].text, '[McpHub] rows: kept 2 of 3 rows (max_rows).');

  // raw returns the child text untouched.
  const untouched = await client.callTool(call('list_rows', { raw: true }));
  assert.match(text(untouched), /"deleted_at": null/);

  // A number that would lose precision keeps the result unrewritten.
  assert.equal(text(await client.callTool(call('big_id'))), '{"id": 12345678901234567890, "note": null}');

  // An out-of-range exponent would come back as null: the result is left as it is.
  const fixed = (value, extra = {}) =>
    client.callTool({
      name: 'mcphub_call',
      arguments: { server: 'db', tool: 'fixed_text', arguments: { text: value }, ...extra }
    });
  assert.equal(text(await fixed('{"a":1e400,"b":null}')), '{"a":1e400,"b":null}');

  // An ordinary decimal with many digits after the point is not an identifier: the result is
  // still shaped. More than 17 significant digits would change, and is left as it is.
  const scored = await fixed('{"score":0.29741863075196406,"results":[{"id":"a","content":"long"}]}', {
    fields: ['id']
  });
  assert.equal(text(scored), '{"score":0.29741863075196406,"results":[{"id":"a"}]}');
  assert.equal(
    text(await fixed('{"amount":1234.12345678901234567,"note":null}')),
    '{"amount":1234.12345678901234567,"note":null}'
  );

  // A __proto__ key is data like any other.
  assert.equal(text(await fixed('{"__proto__":{"x":1},"b":2,"c":null}')), '{"__proto__":{"x":1},"b":2}');

  // fields on a result without rows is said, not silently ignored.
  const noRows = await fixed('{"id":1,"name":"alpha"}', { fields: ['id'] });
  assert.equal(text(noRows), '{"id":1,"name":"alpha"}');
  assert.match(noRows.content[1].text, /fields and max_rows ignored/);

  // A cut never splits a character, and a one-char read on an emoji still moves forward.
  const emoji = await fixed(`${'a'.repeat(999)}😀${'b'.repeat(10)}`, { max_chars: 1000 });
  assert.equal(text(emoji), 'a'.repeat(999));
  const emojiHandle = /"handle":"(r\d+)","offset":999/.exec(emoji.content[1].text)?.[1];
  assert.ok(emojiHandle, emoji.content[1].text);
  const readLocal = (args) =>
    client.callTool({ name: 'mcphub_call', arguments: { server: 'mcphub', tool: 'read_result', arguments: args } });
  const oneChar = await readLocal({ handle: emojiHandle, offset: 999, length: 1 });
  assert.equal(text(oneChar), '😀');
  assert.match(oneChar.content[1].text, /Next offset: 1001\./);
  const inside = await readLocal({ handle: emojiHandle, offset: 1000 });
  assert.equal(inside.isError, true);
  assert.match(text(inside), /inside a character/);

  // Terminal noise goes: colour codes, a progress bar redrawn in place, the same line many times.
  const noisy = [
    '\u001b[32mPASS\u001b[0m suite one',
    'downloading 10%\rdownloading 55%\rdownloading 100%',
    ...Array.from({ length: 7 }, () => 'warning: deprecated call'),
    'done',
  ].join('\n');
  const quiet = await fixed(noisy);
  assert.equal(text(quiet), 'PASS suite one\ndownloading 100%\nwarning: deprecated call\n[McpHub: the line above came 7 times in a row]\ndone');
  assert.match(quiet.content[1].text, /Terminal noise removed/);
  assert.equal(text(await fixed(noisy, { raw: true })), noisy);
  // An ordinary text, a source file with a few equal lines, Windows line endings: untouched.
  for (const plain of ['one\ntwo\n\n\nthree', 'if (a) {\n}\n}\n}\n}\nend', 'line one\r\nline two\r\n', 'a,b\n1,2']) {
    const same = await fixed(plain);
    assert.equal(text(same), plain);
    assert.equal(same.content.length, 1, plain);
  }

  // Short lines repeated in a row are data, not noise; an odd line ending loses nothing.
  for (const data of ['0\n0\n0\n0\n0\n0', 'a\n}\n}\n}\n}\n}\n}', '---\n---\n---\n---\n---', 'x\r\r\ny']) {
    const same = await fixed(data);
    assert.equal(text(same), data);
    assert.equal(same.content.length, 1, JSON.stringify(data));
  }
  // JSON that McpHub does not rewrite (a 16-digit number) is not cleaned either, and says why a format was skipped.
  const bigNumber = `[\n{"id":12345678901234567},\n${Array.from({ length: 6 }, () => '{"status":"pending","count":0},').join('\n')}\n{"id":2}\n]`;
  assert.equal(text(await fixed(bigNumber)), bigNumber);
  const skipped = await fixed(bigNumber, { format: 'csv' });
  assert.equal(text(skipped), bigNumber);
  assert.match(skipped.content[1].text, /format csv not applied/);

  // csv: one header line and one line per row, cells quoted only when needed.
  const people = [{ id: 1, name: 'Ann, Lee', tags: ['a', 'b'] }, { id: 2, name: 'Bob "B"', city: 'Paris' }];
  assert.equal(text(await fixed(JSON.stringify(people), { format: 'csv' })), 'id,name,tags,city\n1,"Ann, Lee","[""a"",""b""]",\n2,"Bob ""B""",,Paris');
  assert.equal(
    text(await fixed(JSON.stringify({ total: 2, rows: [{ id: 1 }, { id: 2 }] }), { format: 'csv', fields: ['id'] })),
    '# total: 2\n# rows:\nid\n1\n2'
  );
  assert.equal(
    text(await fixed(JSON.stringify({ note: 'two\nlines', rows: [{ id: 1 }] }), { format: 'csv' })),
    '# note: "two\\nlines"\n# rows:\nid\n1'
  );
  assert.match((await fixed('[{},{}]', { format: 'csv' })).content[1].text, /csv needs a list of rows/);
  const notRows = await fixed('{"a":{"b":1}}', { format: 'csv' });
  assert.equal(text(notRows), '{"a":{"b":1}}');
  assert.match(notRows.content[1].text, /csv needs a list of rows/);

  // A cut result can be searched instead of read through: the passages that hold the words, with their place.
  const haystack = `${'filler '.repeat(300)}first needle here ${'filler '.repeat(300)}the needle and the thread together ${'filler '.repeat(300)}`;
  const cutHay = await fixed(haystack, { max_chars: 1000 });
  const hayHandle = /"handle":"(r\d+)","query"/.exec(cutHay.content[1].text)?.[1];
  assert.ok(hayHandle, cutHay.content[1].text);
  const searchLocal = (args) =>
    client.callTool({ name: 'mcphub_call', arguments: { server: 'mcphub', tool: 'search_result', arguments: args } });
  const found = await searchLocal({ handle: hayHandle, query: 'Needle thread', context: 40 });
  assert.equal(found.content.length, 3);
  assert.match(found.content[0].text, /^\[chars \d+ to \d+\]\n.*first needle here/s);
  assert.match(found.content[1].text, /the needle and the thread together/);
  assert.match(found.content[2].text, /2 of 2 passages shown, 3 matches in \d+ chars\./);
  assert.ok(found.content.map((item) => item.text).join('').length < 600, 'a search answers in a few hundred chars');
  // The offset it gives is the one read_result takes.
  const at = Number(/^\[chars (\d+) to/.exec(found.content[1].text)[1]);
  assert.equal(text(await readLocal({ handle: hayHandle, offset: at, length: 30 })), haystack.slice(at, at + 30));
  // The passage holding both words comes first when only one is asked for.
  const best = await searchLocal({ handle: hayHandle, query: 'needle thread', context: 40, max_matches: 1 });
  assert.match(best.content[0].text, /thread together/);
  const none = await searchLocal({ handle: hayHandle, query: 'absent', context: 40 });
  assert.match(text(none), /No match for "absent"/);
  const partly = await searchLocal({ handle: hayHandle, query: 'needle absent', context: 40 });
  assert.match(partly.content.at(-1).text, /Never found: "absent"\./);
  // Letters whose lower case is longer, and characters made of two units: the places given stay right.
  const tricky = `${'İ'.repeat(40)} ${'😀'.repeat(60)}needle ${'z'.repeat(1200)}`;
  const trickyCut = await fixed(tricky, { max_chars: 1000 });
  const trickyHandle = /"handle":"(r\d+)","query"/.exec(trickyCut.content[1].text)?.[1];
  const inTricky = await searchLocal({ handle: trickyHandle, query: 'NEEDLE', context: 21 });
  const trickyFrom = Number(/^\[chars (\d+) to/.exec(inTricky.content[0].text)[1]);
  assert.match(inTricky.content[0].text, /needle/);
  const reread = await readLocal({ handle: trickyHandle, offset: trickyFrom, length: 60 });
  assert.notEqual(reread.isError, true, text(reread));
  assert.ok(text(reread).includes('needle'));
  // A very common word does not hide a rare one, and the answer stays small whatever is asked.
  const log = `${'the quick line\n'.repeat(9000)}one error at the end\n`;
  const logCut = await fixed(log, { max_chars: 1000 });
  const logHandle = /"handle":"(r\d+)","query"/.exec(logCut.content[1].text)?.[1];
  const rare = await searchLocal({ handle: logHandle, query: 'the error', context: 2000, max_matches: 50 });
  assert.doesNotMatch(rare.content.at(-1).text, /Never found/);
  assert.match(rare.content.at(-1).text, /5001\+ matches|\d+\+ matches/);
  assert.ok(rare.content.some((item) => item.text.includes('one error at the end')), 'the passage with both words is shown');
  assert.ok(rare.content.map((item) => item.text).join('').length < 40_000, 'bounded answer');
  assert.equal((await searchLocal({ handle: 'r999', query: 'x' })).isError, true);
  assert.equal((await searchLocal({ handle: hayHandle, query: '  ' })).isError, true);
  assert.equal((await searchLocal({ handle: hayHandle, query: 'x', context: 5 })).isError, true);

  // A large list answered without fields or max_rows reminds the agent of them and auto-formats
  // homogeneous tables as TOON; explicit format: "json" keeps exact JSON; a shaped call drops the reminder.
  const manyRows = JSON.stringify({ rows: Array.from({ length: 200 }, (_, id) => ({ id, label: 'x'.repeat(40) })) });
  const hinted = await fixed(manyRows);
  assert.match(text(hinted), /^rows\[200\]\{id,label\}:/);
  assert.ok(text(hinted).length < manyRows.length, 'auto-TOON shrinks homogeneous tables');
  assert.match(hinted.content[1].text, /Large result: \d+ chars for 200 rows\. Next time pass fields/);
  assert.match(hinted.content[1].text, /Formatted as TOON/);
  const hintedJson = await fixed(manyRows, { format: 'json' });
  assert.equal(text(hintedJson), manyRows);
  assert.match(hintedJson.content[1].text, /Large result: \d+ chars for 200 rows\. Next time pass fields/);
  assert.equal((await fixed(manyRows, { max_rows: 150, format: 'json' })).content[1].text, '[McpHub] rows: kept 150 of 200 rows (max_rows).');

  // The advice reaches every client at startup.
  assert.match(client.getInstructions() ?? '', /pass fields .* and max_rows/);

  // An app that does not read the skills on disk (here an unknown one, like the Claude desktop
  // app) is told once, after the advice, how many there are and how to ask for them.
  assert.ok(client.getInstructions().endsWith(` ${skillsNoticeLine}`), client.getInstructions());
  assert.ok(client.getInstructions().length < 4096);
  // Which app is told, for which agents folder, is checked by the unit tests of
  // src/native_client/skills.rs. The Claude desktop app shows its model the tools, not the
  // instructions: the same apps are also told in the description of mcphub_call, the tool that
  // lists and reads the skills. Every other tool is left as it is.
  const callDescription =
    'Call one child MCP tool directly with project-level resource and server guards. Unknown tool or server names return the closest matching tools; wrong arguments return the tool\'s signature. For a list result, pass fields and max_rows to keep it small.';
  const skillsToolNote =
    ' Also serves the user\'s agent skills (playbooks, how-tos) this app does not load: server "mcphub", tool "skills_list" lists them, tool "skill_read" with arguments {"name":"<skill>"} reads one before a task it covers.';
  const listedTools = (await client.listTools()).tools;
  assert.equal(
    listedTools.find((tool) => tool.name === 'mcphub_call').description,
    `${callDescription}${skillsToolNote}`
  );
  assert.deepEqual(
    listedTools.filter((tool) => /skill/i.test(tool.description)).map((tool) => tool.name),
    ['mcphub_call']
  );

  // A skill read through the hub is cut like any long result, and read on with its handle.
  const skill = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mcphub', tool: 'skill_read', arguments: { name: 'deploy' }, max_chars: 1000 }
  });
  assert.equal(text(skill).length, 1000);
  assert.match(text(skill), /^\{"name":"deploy","origin":"perso","content":"# Deploy\\nstep /);
  const skillHandle = skill.content[1].text.match(/"handle":"(r\w+)"/)?.[1];
  assert.ok(skillHandle, skill.content[1].text);
  const skillRest = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mcphub', tool: 'read_result', arguments: { handle: skillHandle, offset: 1000 } }
  });
  assert.match(text(skillRest), /step step /);

  // An argument error comes back with the tool's input schema, so the next call is the right
  // one: the schema the daemon joins to a call it refuses, without what does not help to write
  // a call. A field named like a schema keyword is still a field.
  const refusedCall = await client.callTool(call('act', { arguments: { steps: [{ click: 'e2' }] } }));
  assert.equal(refusedCall.isError, true);
  assert.equal(refusedCall.content[0].text, `MCP error -32602: ${refusedArgument.message}`);
  assert.equal(
    refusedCall.content[1].text,
    `Input schema of db/act: ${JSON.stringify({
      type: 'object',
      properties: {
        actions: {
          type: 'array',
          description: 'Steps, in order.',
          items: {
            type: 'object',
            properties: {
              do: { type: 'string', enum: ['click', 'fill'], description: 'What to do.' },
              title: { type: 'string', description: 'A field named like a schema keyword.' }
            },
            required: ['do']
          }
        },
        snapshot: { type: 'boolean' }
      },
      required: ['actions']
    })}`
  );
  // A daemon that joins a signature: the signature alone, even when it cut optional arguments.
  const actSignature = 'db.act_signed(actions: [{do: "click"|"fill", title?: str}], snapshot?: bool)';
  const signed = await client.callTool(
    call('act_signed', { arguments: { steps: [], signature: actSignature } })
  );
  assert.deepEqual(
    signed.content.map((item) => item.text),
    [`MCP error -32602: ${refusedArgument.message}`, `Signature (? = optional): ${actSignature}`]
  );
  const cutSignature = await client.callTool(
    call('act_signed', { arguments: { steps: [], signature: 'db.act_signed(a: str, ...)' } })
  );
  assert.equal(cutSignature.content[1].text, 'Signature (? = optional): db.act_signed(a: str, ...)');
  // `server.tool` or `server/tool` without server: the guards and the call see the real server.
  for (const named of ['db.read_row', 'db/read_row']) {
    await client.callTool({ name: 'mcphub_call', arguments: { tool: named, arguments: { id: 7 } } });
    assert.equal(received.at(-1).server, 'db');
    assert.equal(received.at(-1).tool, 'read_row');
  }
  const unnamed = await client.callTool({ name: 'mcphub_call', arguments: { tool: 'read_row' } });
  assert.equal(unnamed.isError, true);
  assert.match(text(unnamed), /Missing server/);
  // A validation error the server itself returns: the schema of the schema cache, whatever the
  // spelling of the server and the case of the tool.
  const leanRowSchema =
    '{"type":"object","properties":{"id":{"type":"integer","description":"Row number."},"columns":{"type":"array","items":{"type":"string"}}},"required":["id"]}';
  for (const [server, tool] of [
    ['db', 'read_row'],
    ['DB', 'Read_Row']
  ]) {
    const invalidValue = await client.callTool({
      name: 'mcphub_call',
      arguments: { server, tool, arguments: { id: 'seven' } }
    });
    assert.equal(invalidValue.isError, true);
    assert.deepEqual(
      invalidValue.content.map((item) => item.text),
      [invalidRowId, `Input schema of ${server}/${tool}: ${leanRowSchema}`]
    );
  }
  // In a batch, with the error of its call.
  const batchedError = JSON.parse(
    text(
      await client.callTool({
        name: 'mcphub_batch',
        arguments: { calls: [{ id: 'row', server: 'db', tool: 'read_row', arguments: { id: 'seven' } }] }
      })
    )
  ).results[0];
  assert.equal(batchedError.ok, false);
  assert.equal(batchedError.result, `${invalidRowId}\nInput schema of db/read_row: ${leanRowSchema}`);
  // Not an argument error, or a tool the cache does not know: the error as it is.
  const upstream = await client.callTool(call('failing_report'));
  assert.deepEqual(upstream.content, [{ type: 'text', text: 'upstream answered HTTP 500' }]);
  const uncached = await client.callTool(call('read_row', { server: 'ledger', arguments: { id: 'seven' } }));
  assert.deepEqual(uncached.content, [{ type: 'text', text: invalidRowId }]);
  // A schema too long loses the descriptions of its nested fields, then keeps its arguments only.
  const nestedField = (description) => ({ type: 'string', description });
  const longSchema = (propertyCount, nestedDescription) => ({
    type: 'object',
    properties: Object.fromEntries(
      Array.from({ length: propertyCount }, (_, index) => [
        `field_${index}`,
        {
          type: 'object',
          description: `Field ${index}.`,
          properties: { value: nestedField(nestedDescription) }
        }
      ])
    ),
    required: ['field_0']
  });
  const schemaOf = async (schema) => {
    const answer = await client.callTool(call('huge', { arguments: { steps: schema } }));
    return JSON.parse(answer.content[1].text.replace('Input schema of db/huge: ', ''));
  };
  const withoutNested = await schemaOf(longSchema(40, 'x'.repeat(200)));
  assert.equal(withoutNested.properties.field_0.description, 'Field 0.');
  assert.deepEqual(withoutNested.properties.field_0.properties.value, { type: 'string' });
  const argumentsOnly = await schemaOf(longSchema(400, 'x'.repeat(200)));
  assert.equal(Object.keys(argumentsOnly.arguments).length, 400);
  assert.equal(argumentsOnly.arguments.field_0, 'object');
  assert.deepEqual(argumentsOnly.required, ['field_0']);
  assert.match(argumentsOnly.note, /mcphub_search .* expand=true/);

  // format toon writes the rows once under one header line.
  const toon = await client.callTool(call('list_rows', { format: 'toon', fields: ['id', 'name'] }));
  assert.equal(text(toon), 'rows[3]{id,name}:\n  1,alpha\n  2,beta\n  3,gamma\ntags: []');

  // An alias a project leaves out refuses its argument in a script too, with the message of
  // mcphub_call: the daemon applies these refused_args to every mcp.call.
  const refusedArgs = (project, ...servers) => {
    const message = (label, alias) =>
      `No ${label} is declared for ${project}: add aliases.${alias} to this project in ${join(home, 'projects.json')} (read again on the next call).`;
    const every = {
      supabase: [{ argument: 'project_id', message: message('Supabase project', 'supabaseProjectId') }],
      'app-store-connect': [{ argument: 'appId', message: message('App Store app', 'appStoreAppId') }],
      'appstore-operator': [{ argument: 'appId', message: message('App Store app', 'appStoreAppId') }],
      'cf-orchestrator': [
        {
          argument: 'cf_project_name',
          tools: ['add_project'],
          message: message('Cloudflare project', 'cloudflareProject')
        }
      ]
    };
    return Object.fromEntries(servers.map((server) => [server, every[server]]));
  };
  const appAndSite = ['app-store-connect', 'appstore-operator', 'cf-orchestrator'];

  // A script outside any project runs without a policy, except for servers owned by a project.
  const run = (extra = {}) => client.callTool({ name: 'mcphub_run', arguments: { code: 'return 42;', ...extra } });
  assert.equal(JSON.parse(text(await run())).result, 42);
  assert.deepEqual(runs.at(-1).policy, { denied_servers: ['acme-crm'] });

  // mcphub_status leaves out disabled servers and the settings block unless asked.
  const statusOf = async (args) =>
    JSON.parse(text(await client.callTool({ name: 'mcphub_status', arguments: args })));
  const brief = await statusOf({});
  assert.deepEqual(
    brief.servers.map((server) => server.name),
    ['db']
  );
  assert.equal(brief.settings, undefined);
  assert.match(brief.omitted, /^1 disabled server and the hub settings; pass all: true/);
  const everything = await statusOf({ all: true });
  assert.deepEqual(
    everything.servers.map(({ name, disabled }) => ({ name, disabled })),
    [
      { name: 'db', disabled: undefined },
      { name: 'archive', disabled: true }
    ]
  );
  assert.deepEqual(everything.settings, { preload: 'none' });
  assert.equal(everything.omitted, undefined);
  // A disabled server asked for by name is shown.
  const asked = await statusOf({ server: 'archive' });
  assert.deepEqual(asked.servers.map((server) => server.name), ['archive']);
  assert.match(asked.omitted, /^the hub settings/);

  // Each run counts once, with the tool calls its script made: the round trips it saved.
  const savingsReport = JSON.parse(text(await client.callTool({ name: 'mcphub_savings', arguments: {} })));
  const codeMode = savingsReport.codeMode;

  // Each server is listed with its calls and the bytes it sent to the agent, heaviest first.
  const perServer = savingsReport.perServer.servers;
  assert.ok(perServer.length > 0);
  for (const entry of perServer) {
    assert.ok(entry.calls > 0 && entry.resultBytes > 0, JSON.stringify(entry));
    assert.equal(entry.approximateTokens, Math.round(entry.resultBytes / 4));
    // Size returned by the child server before shaping, and what shaping removed from it.
    assert.ok(entry.rawBytes > 0 && entry.savedBytes >= 0 && entry.savedBytes < entry.rawBytes, JSON.stringify(entry));
    assert.equal(entry.approximateTokensSaved, Math.round(entry.savedBytes / 4));
  }
  const shaping = savingsReport.perServer.shaping;
  assert.equal(shaping.rawBytes, perServer.reduce((sum, entry) => sum + entry.rawBytes, 0));
  assert.equal(shaping.savedBytes, perServer.reduce((sum, entry) => sum + entry.savedBytes, 0));
  assert.ok(shaping.savedPercent >= 0 && shaping.savedPercent <= 100, JSON.stringify(shaping));
  assert.deepEqual(perServer.map((entry) => entry.resultBytes), perServer.map((entry) => entry.resultBytes).sort((a, b) => b - a));
  // A call refused before any result came back (bad shaping arguments) is counted in the total only.
  const deliveredCalls = perServer.reduce((sum, entry) => sum + entry.calls, 0);
  assert.ok(deliveredCalls > 0 && deliveredCalls <= savingsReport.actualUsage.calls);
  assert.equal(savingsReport.actualUsage.byServer, undefined);
  assert.equal(codeMode.runs, 1);
  assert.equal(codeMode.callsInsideScripts, 2);
  assert.equal(codeMode.roundTripsSaved, 1);

  // Inside a project the daemon receives the same rules mcphub_call enforces.
  assert.equal(JSON.parse(text(await run({ working_dir: acme }))).policy, 'enforced');
  assert.deepEqual(runs.at(-1).policy, {
    allowed_servers: ['db', 'supabase', 'acme-crm'],
    pinned_args: { supabase: { project_id: 'ref-acme' } },
    refused_args: refusedArgs('acme', ...appAndSite)
  });

  // A project without aliases says what is missing instead of failing on undefined.
  const bare = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'supabase', tool: 'read_row', arguments: { project_id: 'x' }, project: 'bare' }
  });
  assert.equal(bare.isError, true);
  assert.match(text(bare), /No Supabase project is declared for bare/);

  // The folder decides the project: `project` cannot swap a project's rules for another's.
  const swapped = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mail', tool: 'read_row', arguments: {}, project: 'open', working_dir: acme }
  });
  assert.equal(swapped.isError, true);
  assert.match(text(swapped), /Project "open" refused: .* belongs to project "acme"/);
  assert.equal(received.filter((item) => item.server === 'mail' && item.tool === 'read_row').length, 0);
  const same = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'db', tool: 'read_row', arguments: {}, project: 'acme', working_dir: acme }
  });
  assert.equal(text(same), 'done read_row');

  // A search names tools and servers: both follow the project's rules. Outside any project,
  // a server owned by a project stays out of sight.
  const searchFrom = async (working_dir) =>
    JSON.parse(text(await client.callTool({ name: 'mcphub_search', arguments: { query: 'read a row', working_dir } })));
  const names = (items) => items.map((item) => item.server);
  const fromAcme = await searchFrom(acme);
  assert.deepEqual(names(fromAcme.results), ['db', 'acme-crm']);
  assert.deepEqual(names(fromAcme.servers), ['acme-crm', 'db']);
  assert.deepEqual(fromAcme.servers[1], { server: 'db', all_tools: ['act', 'read_row'] });
  assert.equal(fromAcme.project.policy, 'enforced');
  const fromElsewhere = await searchFrom(join(home, 'elsewhere'));
  assert.deepEqual(names(fromElsewhere.results), ['db', 'mail']);
  assert.deepEqual(names(fromElsewhere.servers), ['mail', 'db']);

  // A link to a project folder, or another letter case on macOS, stays in that project.
  await mkdir(acme, { recursive: true });
  await symlink(acme, join(home, 'acme-link'));
  const viaLink = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mail', tool: 'read_row', arguments: {}, working_dir: join(home, 'acme-link', 'src') }
  });
  assert.equal(viaLink.isError, true);
  assert.match(text(viaLink), /not allowed for project "acme"/);
  if (process.platform === 'darwin') {
    const otherCase = await client.callTool({
      name: 'mcphub_call',
      arguments: { server: 'mail', tool: 'read_row', arguments: {}, working_dir: join(home, 'ACME') }
    });
    assert.equal(otherCase.isError, true);
    assert.match(text(otherCase), /not allowed for project "acme"/);
  }
  assert.equal(received.filter((item) => item.server === 'mail' && item.tool === 'read_row').length, 0);

  // allowedServers ["*"] opens every server and keeps the pinned identifiers.
  const open = join(home, 'open');
  const anyServer = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'mail', tool: 'read_row', arguments: {}, working_dir: open }
  });
  assert.equal(text(anyServer), 'done read_row');
  const wrongProject = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'supabase', tool: 'read_row', arguments: { project_id: 'other' }, working_dir: open }
  });
  assert.equal(wrongProject.isError, true);
  assert.match(text(wrongProject), /Supabase project mismatch for open/);
  // Same rules whatever the spelling the daemon would resolve (case, '-', '_').
  for (const spelling of ['Supabase', 'SUPA_BASE', 'supa-base']) {
    const variant = await client.callTool({
      name: 'mcphub_call',
      arguments: { server: spelling, tool: 'read_row', arguments: { project_id: 'other' }, working_dir: open }
    });
    assert.equal(variant.isError, true, spelling);
    assert.match(text(variant), /Supabase project mismatch for open/);
  }
  for (const spelling of ['ACME_CRM', 'Acme-Crm']) {
    const owned = await client.callTool({
      name: 'mcphub_call',
      arguments: { server: spelling, tool: 'read_row', arguments: {}, working_dir: open }
    });
    assert.equal(owned.isError, true, spelling);
    assert.match(text(owned), /belongs to project "acme"/);
  }
  assert.equal(received.filter((item) => item.arguments?.project_id === 'other').length, 0);
  await run({ working_dir: open });
  assert.deepEqual(runs.at(-1).policy, {
    denied_servers: ['acme-crm'],
    pinned_args: { supabase: { project_id: 'ref-open' } },
    refused_args: refusedArgs('open', ...appAndSite)
  });

  // pinnedArgs: any server pins any argument, with one check for call, batch and run.
  const pinnedDir = join(home, 'pinned');
  const pinnedCall = (server, tool, args, extra = {}) =>
    client.callTool({
      name: 'mcphub_call',
      arguments: { server, tool, arguments: args, working_dir: pinnedDir, ...extra }
    });
  const sentTo = (tool) => received.filter((item) => item.tool === tool);
  assert.equal(text(await pinnedCall('weather', 'forecast', { region: 'eu', units: 2, city: 'Lyon' })), 'done forecast');
  // A pinned argument left out is neither refused nor filled in: the call goes as written.
  assert.equal(text(await pinnedCall('weather', 'forecast', { city: 'Lyon' })), 'done forecast');
  assert.deepEqual(sentTo('forecast').at(-1).arguments, { city: 'Lyon' });
  // The daemon is told which arguments are pinned, so it never renames an unknown one onto them.
  assert.deepEqual(sentTo('forecast').at(-1)._mcphub_context.pinned_arguments, ['region', 'units']);
  assert.equal(text(await pinnedCall('weather', 'forecast', { region: null })), 'done forecast');
  const forecasts = sentTo('forecast').length;
  const otherRegion = await pinnedCall('weather', 'forecast', { region: 'us' });
  assert.equal(otherRegion.isError, true);
  assert.match(
    text(otherRegion),
    /Argument "region" of server "weather" is pinned for project "pinned": got "us" \(string\)\. Pass "eu" \(string\) or leave "region" out; the value comes from pinnedArgs\.weather\.region of this project in .*projects\.json\./
  );
  // The type counts: "2" is not 2.
  const wrongType = await pinnedCall('weather', 'forecast', { units: '2' });
  assert.equal(wrongType.isError, true);
  assert.match(text(wrongType), /got "2" \(string\)\. Pass 2 \(number\)/);
  assert.match(text(await pinnedCall('weather', 'forecast', { region: ['eu'] })), /got \["eu"\] \(array\)/);
  // Neither the spelling of the server or of the argument, nor nesting, gets around a pin.
  for (const [server, args] of [
    ['WEATHER', { Region: 'us' }],
    ['weather', { filters: [{ city: 'Lyon', region: 'us' }] }],
    ['task_board', { boardId: 'b-2' }],
    ['taskboard', { card: { 'Board-ID': 'b-2' } }]
  ]) {
    const variant = await pinnedCall(server, 'forecast', args);
    assert.equal(variant.isError, true, JSON.stringify([server, args]));
    assert.match(text(variant), /is pinned for project "pinned"/);
  }
  assert.equal(text(await pinnedCall('task_board', 'forecast', { boardId: 'b-1' })), 'done forecast');
  assert.equal(sentTo('forecast').length, forecasts + 1);
  // A batch checks each call on its own: the one aimed elsewhere is refused, the others run.
  const pinnedBatch = JSON.parse(
    text(
      await client.callTool({
        name: 'mcphub_batch',
        arguments: {
          working_dir: pinnedDir,
          calls: [
            { id: 'ok', server: 'weather', tool: 'forecast', arguments: { region: 'eu' } },
            { id: 'elsewhere', server: 'weather', tool: 'forecast', arguments: { region: 'us' } },
            { id: 'nested', server: 'Task-Board', tool: 'forecast', arguments: { cards: [{ board_id: 'b-9' }] } },
            { id: 'app', server: 'app-store-connect', tool: 'forecast', arguments: { appId: '999' } }
          ]
        }
      })
    )
  ).results;
  assert.deepEqual(pinnedBatch.map((item) => [item.id, item.ok]), [
    ['ok', true],
    ['elsewhere', false],
    ['nested', false],
    ['app', false]
  ]);
  assert.match(pinnedBatch[1].error, /Argument "region" of server "weather" is pinned/);
  assert.match(pinnedBatch[2].error, /Argument "board_id" of server "Task-Board" is pinned/);
  assert.match(pinnedBatch[3].error, /App Store app mismatch for pinned: expected 1234567890\./);
  assert.equal(sentTo('forecast').length, forecasts + 2);
  // A script gets the same pins: the daemon applies them to every mcp.call.
  await run({ working_dir: pinnedDir });
  assert.deepEqual(runs.at(-1).policy, {
    denied_servers: ['acme-crm'],
    pinned_args: {
      weather: { region: 'eu', units: 2 },
      'Task-Board': { board_id: 'b-1' },
      'app-store-connect': { appId: '1234567890' },
      'appstore-operator': { appId: '1234567890' },
      'cf-orchestrator': { cf_project_name: 'pinned-web' }
    },
    // Every alias it declares is pinned; only the one it leaves out is refused.
    refused_args: refusedArgs('pinned', 'supabase')
  });
  // A project that declares none of the three aliases refuses all three arguments.
  await run({ project: 'bare' });
  assert.deepEqual(runs.at(-1).policy, {
    allowed_servers: ['supabase'],
    denied_servers: ['acme-crm'],
    refused_args: refusedArgs('bare', 'supabase', ...appAndSite)
  });
  // Outside any project, still no rule on these arguments.
  await run({ working_dir: join(home, 'elsewhere') });
  assert.deepEqual(runs.at(-1).policy, { denied_servers: ['acme-crm'] });
  // A daemon that predates refused_args gets the argument pinned to null, which it refuses
  // too; the Cloudflare rule, limited to add_project, cannot be written that way.
  declareRefusedArgs = false;
  const olderDaemon = new Client({ name: 'mcphub-offline-older-daemon', version: '1.0.0' });
  await olderDaemon.connect(
    new StdioClientTransport({
      command: testClient.command,
      args: testClient.args,
      cwd: new URL('.', import.meta.url).pathname,
      env: { ...process.env, ...testClient.env, ...clientEnv },
      stderr: 'pipe'
    })
  );
  try {
    await olderDaemon.callTool({ name: 'mcphub_run', arguments: { code: 'return 42;', working_dir: pinnedDir } });
    assert.deepEqual(runs.at(-1).policy, {
      denied_servers: ['acme-crm'],
      pinned_args: {
        weather: { region: 'eu', units: 2 },
        'Task-Board': { board_id: 'b-1' },
        supabase: { project_id: null },
        'app-store-connect': { appId: '1234567890' },
        'appstore-operator': { appId: '1234567890' },
        'cf-orchestrator': { cf_project_name: 'pinned-web' }
      }
    });
    await olderDaemon.callTool({ name: 'mcphub_run', arguments: { code: 'return 42;', working_dir: open } });
    assert.deepEqual(runs.at(-1).policy, {
      denied_servers: ['acme-crm'],
      pinned_args: {
        supabase: { project_id: 'ref-open' },
        'app-store-connect': { appId: null },
        'appstore-operator': { appId: null }
      }
    });
  } finally {
    declareRefusedArgs = true;
    await olderDaemon.close();
  }
  // The three alias shortcuts refuse what they always refused.
  for (const server of ['app-store-connect', 'appstore_operator']) {
    const otherApp = await pinnedCall(server, 'list_builds', { appId: '999' });
    assert.equal(otherApp.isError, true, server);
    assert.match(text(otherApp), /App Store app mismatch for pinned: expected 1234567890\./);
    assert.equal(text(await pinnedCall(server, 'list_builds', { appId: '1234567890' })), 'done list_builds');
    assert.equal(text(await pinnedCall(server, 'list_builds', {})), 'done list_builds');
  }
  const otherSite = await pinnedCall('cf-orchestrator', 'add_project', { cf_project_name: 'other-web' });
  assert.equal(otherSite.isError, true);
  assert.match(text(otherSite), /Cloudflare project mismatch for pinned: expected pinned-web\./);
  // The daemon runs the tool whose name differs only by case or dashes: the pin follows it.
  for (const spelled of ['add-project', 'Add_Project']) {
    const respelled = await pinnedCall('cf-orchestrator', spelled, { cf_project_name: 'other-web' });
    assert.equal(respelled.isError, true, spelled);
  }
  // `server.tool` without server: the pin sees the real server too.
  const qualified = await client.callTool({
    name: 'mcphub_call',
    arguments: { tool: 'cf-orchestrator.add_project', arguments: { cf_project_name: 'other-web' }, working_dir: pinnedDir }
  });
  assert.equal(qualified.isError, true);
  assert.equal(
    text(await pinnedCall('cf-orchestrator', 'add_project', { cf_project_name: 'pinned-web' })),
    'done add_project'
  );
  // In mcphub_call the Cloudflare alias only guards add_project, as it always did.
  assert.equal(
    text(await pinnedCall('cf-orchestrator', 'deploy_status', { cf_project_name: 'other-web' })),
    'done deploy_status'
  );
  // An alias left out refuses its argument and says which alias to add.
  const noSupabase = await pinnedCall('supabase', 'read_row', { project_id: 'x' });
  assert.equal(noSupabase.isError, true);
  assert.match(text(noSupabase), /No Supabase project is declared for pinned: add aliases\.supabaseProjectId/);
  const noApp = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'app-store-connect', tool: 'list_builds', arguments: { appId: '999' }, working_dir: open }
  });
  assert.equal(noApp.isError, true);
  assert.match(text(noApp), /No App Store app is declared for open: add aliases\.appStoreAppId/);
  // A project without a pin for a server, or no project at all, lets the argument through.
  for (const extra of [{ working_dir: open }, { working_dir: join(home, 'elsewhere') }]) {
    const free = await client.callTool({
      name: 'mcphub_call',
      arguments: { server: 'weather', tool: 'forecast', arguments: { region: 'us' }, ...extra }
    });
    assert.equal(text(free), 'done forecast');
  }

  // A pin that cannot be read is an error on every call until the file is fixed, never ignored.
  const projectsFile = join(home, 'projects.json');
  const validProjects = await readFile(projectsFile, 'utf8');
  const withPinned = async (change) => {
    const edited = JSON.parse(validProjects);
    change(edited.projects.pinned);
    await writeFile(projectsFile, JSON.stringify(edited));
    try {
      const answer = await pinnedCall('weather', 'forecast', { region: 'eu' });
      return answer.isError ? text(answer) : 'accepted';
    } catch (error) {
      return error.message;
    }
  };
  for (const [change, expected] of [
    [(project) => (project.pinnedArgs = ['weather']), /"pinned"\.pinnedArgs must be an object/],
    [(project) => (project.pinnedArgs = { weather: 'eu' }), /must map server "weather" to an object/],
    [(project) => (project.pinnedArgs = { weather: { region: { code: 'eu' } } }), /must pin "weather"\."region" to a string, a number or a boolean/],
    [(project) => (project.pinnedArgs = { weather: { region: null } }), /must pin "weather"\."region"/],
    [(project) => (project.pinnedArgs = { weather: { region: 'eu' }, WEATHER: { region: 'us' } }), /names server "WEATHER" twice/],
    [(project) => (project.pinnedArgs = { weather: { region: 'eu', Region: 'us' } }), /names argument "Region" of server "weather" twice/],
    [
      (project) => (project.pinnedArgs = { 'app-store-connect': { app_id: '999' } }),
      /pins "app-store-connect"\."app_id" to "999" while aliases\.appStoreAppId says "1234567890": keep one of the two/
    ]
  ]) {
    const answer = await withPinned(change);
    assert.match(answer, /Invalid McpHub projects file .*projects\.json/);
    assert.match(answer, expected);
  }
  // pinnedArgs may restate an alias, or pin the Cloudflare project for every tool of the server.
  assert.equal(
    await withPinned((project) => {
      project.pinnedArgs = { 'cf-orchestrator': { cf_project_name: 'pinned-web' } };
    }),
    'accepted'
  );
  const everyTool = await pinnedCall('cf-orchestrator', 'deploy_status', { cf_project_name: 'other-web' });
  assert.equal(everyTool.isError, true);
  assert.match(text(everyTool), /Argument "cf_project_name" of server "cf-orchestrator" is pinned for project "pinned"/);
  await writeFile(projectsFile, validProjects);
  assert.equal(text(await pinnedCall('weather', 'forecast', { region: 'eu' })), 'done forecast');

  // A long text is cut and the rest is read by handle, to the last character.
  const cut = await client.callTool(call('big_text', { max_chars: 1000 }));
  assert.equal(text(cut), 'a'.repeat(1000));
  const handle = /"handle":"(r\d+)","offset":1000/.exec(cut.content[1].text)?.[1];
  // A cut below the minimum is raised to it, with a note, instead of refusing the call.
  const raised = await client.callTool(call('big_text', { max_chars: 300 }));
  assert.notEqual(raised.isError, true);
  assert.equal(text(raised), 'a'.repeat(1000));
  assert.match(raised.content[1].text, /max_chars 300 raised to 1000, its minimum\./);
  assert.ok(handle, cut.content[1].text);
  const readResult = (args) =>
    client.callTool({ name: 'mcphub_call', arguments: { server: 'mcphub', tool: 'read_result', arguments: args } });
  const middle = await readResult({ handle, offset: 1000, length: 1000 });
  assert.equal(text(middle), `${'a'.repeat(500)}${'b'.repeat(500)}`);
  assert.match(middle.content[1].text, /Next offset: 2000\./);
  const tail = await readResult({ handle, offset: 2000 });
  assert.equal(text(tail), 'b'.repeat(1000));
  assert.match(tail.content[1].text, /End of result\./);
  assert.equal((await readResult({ handle: 'r999' })).isError, true);
  assert.equal(received.filter((item) => item.tool === 'read_result').length, 0, 'read_result stays local');

  // In a batch a JSON result is embedded as JSON, not as an escaped string.
  const shapedBatch = await client.callTool({
    name: 'mcphub_batch',
    arguments: {
      calls: [
        { id: 'rows', server: 'db', tool: 'list_rows', arguments: {}, max_rows: 1 },
        { id: 'text', server: 'db', tool: 'read_row', arguments: {} }
      ]
    }
  });
  const shapedResults = JSON.parse(text(shapedBatch)).results;
  assert.deepEqual(shapedResults[0], {
    id: 'rows',
    ok: true,
    status: 'ok',
    result: { rows: [{ id: 1, name: 'alpha' }], tags: [] },
    notes: ['rows: kept 1 of 3 rows (max_rows).']
  });
  assert.equal(shapedResults[1].result, 'done read_row');

  // structuredContent is not sent twice in a batch: the text already holds it, and
  // when there is no text it goes through the same shaping as result (fields, max_rows).
  const structuredBatch = await client.callTool({
    name: 'mcphub_batch',
    arguments: {
      calls: [
        { id: 'both', server: 'db', tool: 'structured_rows', arguments: {}, max_rows: 1 },
        { id: 'only', server: 'db', tool: 'structured_only', arguments: {}, fields: ['id'] }
      ]
    }
  });
  const structuredResults = JSON.parse(text(structuredBatch)).results;
  assert.deepEqual(structuredResults[0], {
    id: 'both',
    ok: true,
    status: 'ok',
    result: { rows: [{ id: 1, name: 'alpha' }] },
    notes: ['rows: kept 1 of 2 rows (max_rows).']
  });
  assert.deepEqual(structuredResults[1], {
    id: 'only',
    ok: true,
    status: 'ok',
    result: { rows: [{ id: 1 }, { id: 2 }] }
  });

  // Tenant: the caller's folders reach the daemon, which decides; the client only
  // lets the tenant's own servers and the shared ones through.
  const beta = join(home, 'beta');
  const tenantCall = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'supabase', tool: 'list_tables', arguments: {}, working_dir: join(beta, 'site') }
  });
  assert.equal(text(tenantCall), 'done list_tables');
  const sent = received.findLast((call) => call.tool === 'list_tables');
  assert.equal(sent._mcphub_context.working_dir, join(beta, 'site'));
  assert.ok(sent._mcphub_context.cwd, 'the client folder goes along');
  // The conversation goes along too: the same id for every call of this client, with the agent's app.
  assert.match(sent._mcphub_context.session, /^[0-9a-f-]{36}$/);
  assert.equal(sent._mcphub_context.session, received.findLast((call) => call._mcphub_context && call !== sent)._mcphub_context.session);
  assert.equal(typeof sent._mcphub_context.client, 'string');
  const outside = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'github', tool: 'list_issues', arguments: {}, working_dir: beta }
  });
  assert.equal(outside.isError, true);
  assert.match(text(outside), /not allowed for project "beta"/);
  assert.equal(received.filter((call) => call.tool === 'list_issues').length, 0);
  // config.json opens two kinds of servers in every client folder: marked "scope": "global",
  // and those expecting a token (the daemon answers with the client's own vault, or refuses).
  // A server with neither stays closed, and so does a disabled one.
  const openConfig = join(home, 'config.json');
  await writeFile(
    openConfig,
    JSON.stringify({
      servers: {
        simulator: { command: 'sim', scope: 'global' },
        mailer: { command: 'mailer', env: { MAILER_KEY: '${MAILER_KEY}' } },
        shell: { command: 'sh' },
        retired: { command: 'old', scope: 'global', disabled: true }
      }
    })
  );
  for (const server of ['simulator', 'mailer']) {
    const opened = await client.callTool({
      name: 'mcphub_call',
      arguments: { server, tool: `open_${server}`, arguments: {}, working_dir: beta }
    });
    assert.equal(text(opened), `done open_${server}`);
  }
  for (const server of ['shell', 'retired']) {
    const closed = await client.callTool({
      name: 'mcphub_call',
      arguments: { server, tool: `open_${server}`, arguments: {}, working_dir: beta }
    });
    assert.equal(closed.isError, true);
    assert.match(text(closed), /not allowed for project "beta"/);
  }
  // Read again when it changes: without the file, nothing is open beyond the client's own list.
  await rm(openConfig);
  const closedAgain = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'simulator', tool: 'open_simulator', arguments: {}, working_dir: beta }
  });
  assert.match(text(closedAgain), /not allowed for project "beta"/);
  const shared = await client.callTool({
    name: 'mcphub_call',
    arguments: { server: 'context7', tool: 'resolve', arguments: {}, working_dir: beta }
  });
  assert.equal(text(shared), 'done resolve');

  // The stdio fallback (its own copy of the OAuth tokens) is left as soon as the daemon is back.
  daemonUp = false;
  const fallbackClient = new Client({ name: 'mcphub-offline-fallback', version: '1.0.0' });
  await fallbackClient.connect(
    new StdioClientTransport({
      command: testClient.command,
      args: testClient.args,
      cwd: new URL('.', import.meta.url).pathname,
      env: {
        ...process.env,
        ...testClient.env,
        MCPHUB_HOME: home,
        MCPHUB_DAEMON_URL: `http://127.0.0.1:${port}`,
        MCPHUB_BINARY: new URL('test-fixtures/fake-stdio-hub.js', import.meta.url).pathname,
        MCPHUB_DAEMON_RETRY_MS: '100'
      },
      stderr: 'pipe'
    })
  );
  try {
    const read = { name: 'mcphub_call', arguments: { server: 'db', tool: 'read_row', arguments: { id: 2 } } };
    assert.equal(text(await fallbackClient.callTool(read)), 'stdio read_row');
    daemonUp = true;
    await new Promise((resolve) => setTimeout(resolve, 150));
    assert.equal(text(await fallbackClient.callTool(read)), 'done read_row');
  } finally {
    await fallbackClient.close();
  }

  // For Claude Code, a fresh trace from the MemoryPilot SessionStart hook means
  // the memory is already in context: bootstrap only asks for the episodes
  // matching the hints. HOME is the test folder, so a trace for ~ can be tested.
  const workspace = join(home, 'workspace');
  const traces = join(home, 'memorypilot', 'session-hook-injections.json');
  const conversationId = 'demo-thread';
  const receipt = (ageMs, root = workspace) => JSON.stringify({
    version: 2,
    injections: [{
      workspace: root,
      conversation_sha256: createHash('sha256').update(`session-start:v2\0claude\0${conversationId}`).digest('hex'),
      at_ms: Date.now() - ageMs
    }]
  });
  const writeTrace = (ageMs, root = workspace) => writeFile(traces, receipt(ageMs, root));
  const recalls = () => [
    received.filter((call) => call.tool === 'recall' && !call.arguments?.episodes_only).length,
    received.filter((call) => call.tool === 'recall' && call.arguments?.episodes_only).length
  ];
  const bootstrap = (hints, caller = claudeCode, thread = conversationId) => ({
    name: 'mcphub_bootstrap',
    ...(caller === claudeCode ? { _meta: {
      'io.modelcontextprotocol/clientInfo': { name: 'claude-code', version: '2.0.0' },
      'com.soflution.mcphub/conversationId': thread
    } } : {}),
    arguments: { working_dir: workspace, ...(hints ? { hints } : {}) }
  });

  declareRunPolicy = false;
  declareTenantContext = false;
  const claudeCode = new Client({ name: 'claude-code', version: '2.0.0' });
  await claudeCode.connect(
    new StdioClientTransport({
      command: testClient.command,
      args: testClient.args,
      cwd: new URL('.', import.meta.url).pathname,
      env: { ...process.env, ...testClient.env, ...clientEnv, HOME: home },
      stderr: 'pipe'
    })
  );
  try {
    // Claude Code reads the skills on its disk: no announcement at startup nor in bootstrap,
    // where the other app gets it.
    assert.doesNotMatch(claudeCode.getInstructions(), /agent skills/);
    assert.match(claudeCode.getInstructions(), /pass fields .* and max_rows/);
    assert.equal(JSON.parse(text(await claudeCode.callTool(bootstrap()))).skills, undefined);
    assert.equal(JSON.parse(text(await client.callTool(bootstrap(undefined, client)))).skills, skillsNoticeLine);
    received.length = 0;

    await claudeCode.callTool(bootstrap('deploy'));
    assert.deepEqual(recalls(), [1, 0], 'no trace: full recall');

    // Without settings.memory, the recall is the MemoryPilot one, argument for argument.
    const recallOf = ({ server, tool, arguments: args, bypass_cache }) => ({ server, tool, args, bypass_cache });
    assert.deepEqual(recallOf(received.at(-1)), {
      server: 'MemoryPilot',
      tool: 'recall',
      args: { working_dir: workspace, hints: 'deploy', mode: 'safe', compact: true },
      bypass_cache: true
    });
    // Nor in a tool description: Claude Code pays for every character of it in each conversation.
    assert.deepEqual(
      (await claudeCode.listTools()).tools.filter((tool) => /skill/i.test(tool.description)),
      []
    );
    assert.equal(
      (await claudeCode.listTools()).tools.find((tool) => tool.name === 'mcphub_bootstrap').description,
      'Call once per conversation. Resolves project aliases and permissions, then recalls compact MemoryPilot context (in Claude Code, when the MemoryPilot SessionStart hook injected it in the last 10 minutes, only the episodes matching hints). This is the only tool that triggers MemoryPilot implicitly. When the result has securityAlerts, tell the user which tools McpHub blocked and why.'
    );

    await writeTrace(60_000);
    const fresh = JSON.parse(text(await claudeCode.callTool(bootstrap('deploy'))));
    assert.deepEqual(recalls(), [1, 1], 'fresh trace: episodes only');
    assert.match(fresh.memory, /SessionStart hook/);
    assert.deepEqual(fresh.episodes, [{ id: 'ep-1' }]);
    assert.deepEqual(recallOf(received.at(-1)), {
      server: 'MemoryPilot',
      tool: 'recall',
      args: { working_dir: workspace, hints: 'deploy', episodes_only: true },
      bypass_cache: true
    });
    assert.match(
      fresh.memory,
      /^Already in context: injected at \S+ by the MemoryPilot SessionStart hook\. Only episodes matching the hints follow\. For a targeted lookup, call mcphub_call with server MemoryPilot, tool recall and hints\.$/
    );

    await claudeCode.callTool(bootstrap());
    assert.deepEqual(recalls(), [1, 1], 'fresh trace, no hints: no call');

    // Another client with the same fresh trace still recalls everything.
    await client.callTool(bootstrap('deploy', client));
    assert.deepEqual(recalls(), [2, 1], 'not Claude Code: full recall');

    await writeTrace(11 * 60_000);
    await claudeCode.callTool(bootstrap('deploy'));
    assert.deepEqual(recalls(), [3, 1], 'stale trace: full recall');

    // A session opened in ~ did not get the memory of the projects inside it.
    await writeTrace(60_000, home);
    await claudeCode.callTool(bootstrap('deploy'));
    assert.deepEqual(recalls(), [4, 1], 'trace for ~: full recall');
    await writeTrace(60_000);
    await claudeCode.callTool(bootstrap('deploy', claudeCode, 'other-thread'));
    assert.deepEqual(recalls(), [5, 1], 'different thread in the same folder: full recall');
    await writeFile(traces, JSON.stringify({ [workspace]: new Date().toISOString() }));
    await claudeCode.callTool(bootstrap('deploy'));
    assert.deepEqual(recalls(), [6, 1], 'legacy workspace-only trace is not proof of delivery');

    // A hub without any memory server: bootstrap answers without memory and without an error.
    await rm(traces);
    const memoryCalls = () => received.filter((call) => ['recall', 'fetch_context'].includes(call.tool)).length;
    for (const answer of ['result', 'throw']) {
      unknownServers.set('MemoryPilot', answer);
      const none = await claudeCode.callTool(bootstrap('deploy'));
      assert.notEqual(none.isError, true, answer);
      const plainBootstrap = JSON.parse(text(none));
      assert.equal(plainBootstrap.workspace, workspace);
      assert.equal(plainBootstrap.policy, 'none: no McpHub project mapping for this folder, every server is reachable');
      assert.equal('memory' in plainBootstrap || 'memoryError' in plainBootstrap || 'episodes' in plainBootstrap, false, answer);
    }
    unknownServers.clear();

    // settings.memory in config.json, read again at each bootstrap, names the memory server.
    const hubConfig = join(home, 'config.json');
    const withConfig = async (config, caller = claudeCode) => {
      await writeFile(hubConfig, config);
      return JSON.parse(text(await caller.callTool(bootstrap('deploy', caller))));
    };
    const withMemory = (memory, caller) => withConfig(JSON.stringify({ settings: { memory } }), caller);
    // false: no memory server, nothing is called.
    let before = memoryCalls();
    const off = await withMemory(false);
    assert.equal(memoryCalls(), before);
    assert.equal('memory' in off || 'memoryError' in off, false);
    assert.equal(off.workspace, workspace);
    // Another server and tool, with fixed arguments next to working_dir, project and hints.
    await writeTrace(60_000);
    const notes = await withMemory({ server: 'notes', tool: 'fetch_context', arguments: { limit: 5 } });
    assert.equal(notes.memory, 'done fetch_context');
    assert.equal('episodes' in notes, false);
    assert.deepEqual(recallOf(received.at(-1)), {
      server: 'notes',
      tool: 'fetch_context',
      args: { working_dir: workspace, hints: 'deploy', limit: 5 },
      bypass_cache: true
    });
    // Its own injection trace: absent, the context is recalled; fresh, it is not recalled again.
    const notesTrace = join(home, 'notes-injections.json');
    const tracedNotes = { server: 'notes', tool: 'fetch_context', injectionTrace: notesTrace };
    before = memoryCalls();
    assert.equal((await withMemory(tracedNotes)).memory, 'done fetch_context');
    assert.equal(memoryCalls(), before + 1, 'no trace file: recalled');
    await writeFile(notesTrace, receipt(60_000));
    const injectedNotes = await withMemory(tracedNotes);
    assert.equal(memoryCalls(), before + 1, 'fresh trace: not recalled again');
    assert.match(
      injectedNotes.memory,
      /^Already in context: injected at \S+ by the notes SessionStart hook\. For a targeted lookup, call mcphub_call with server notes, tool fetch_context and hints\.$/
    );
    assert.equal('episodes' in injectedNotes, false);
    assert.equal((await withMemory(tracedNotes, client)).memory, 'done fetch_context');
    assert.equal(memoryCalls(), before + 2, 'not Claude Code: recalled');
    await writeFile(notesTrace, receipt(11 * 60_000));
    await withMemory(tracedNotes);
    assert.equal(memoryCalls(), before + 3, 'stale trace: recalled');
    // A known server named in the settings keeps its tool, arguments and trace.
    const renamed = await withMemory({ server: 'memory_pilot' });
    assert.deepEqual(renamed.episodes, [{ id: 'ep-1' }]);
    assert.deepEqual(recallOf(received.at(-1)), {
      server: 'memory_pilot',
      tool: 'recall',
      args: { working_dir: workspace, hints: 'deploy', episodes_only: true },
      bypass_cache: true
    });
    // With another tool of that server, its recall arguments and trace no longer apply.
    const otherTool = await withMemory({ server: 'MemoryPilot', tool: 'fetch_context' });
    assert.equal(otherTool.memory, 'done fetch_context');
    assert.deepEqual(received.at(-1).arguments, { working_dir: workspace, hints: 'deploy' });
    // Other settings without a memory entry leave the default in place.
    await withConfig(JSON.stringify({ settings: { agents: { serveSkills: false } } }));
    assert.equal(received.at(-1).server, 'MemoryPilot');
    // A configured server the hub does not have is an error that says where to fix it.
    unknownServers.set('notes', 'result');
    const missing = await withMemory({ server: 'notes', tool: 'fetch_context' });
    assert.match(missing.memoryError, /Unknown server: notes Fix settings\.memory\.server in .*config\.json, or set settings\.memory to false\./);
    assert.equal(missing.workspace, workspace);
    unknownServers.clear();
    // A setting that cannot be read is reported, and nothing is called.
    before = memoryCalls();
    for (const [memory, expected] of [
      ['notes', /settings\.memory in .*config\.json is invalid: it must be false or an object\. Write false for no memory server, or \{ "server": "name", "tool": "name" \}/],
      [true, /it must be false or an object/],
      [{ tool: 'fetch_context' }, /"server" must be a server name/],
      [{ server: 'notes' }, /"tool" must be a tool name/],
      [{ server: 'notes', tool: 'fetch_context', arguments: ['limit'] }, /"arguments" must be an object/],
      [{ server: 'notes', tool: 'fetch_context', injectionTrace: 'notes-injections.json' }, /"injectionTrace" must be an absolute path/],
      [{ server: 'notes', tool: 'fetch_context', trace: notesTrace }, /"trace" is not a known field/]
    ]) {
      const invalid = await withMemory(memory);
      assert.match(invalid.memoryError, expected);
      assert.equal(invalid.workspace, workspace);
      assert.equal('memory' in invalid, false);
    }
    assert.match((await withConfig('{ "settings": ')).memoryError, /settings\.memory cannot be read: .*config\.json is not valid JSON/);
    assert.equal(memoryCalls(), before);
    // The tool description names the memory server set when the client started.
    const describe = async (memory) => {
      await writeFile(hubConfig, JSON.stringify({ settings: { memory } }));
      const started = new Client({ name: 'mcphub-offline-memory', version: '1.0.0' });
      await started.connect(
        new StdioClientTransport({
          command: testClient.command,
          args: testClient.args,
          cwd: new URL('.', import.meta.url).pathname,
          env: { ...process.env, ...testClient.env, ...clientEnv },
          stderr: 'pipe'
        })
      );
      try {
        return (await started.listTools()).tools.find((tool) => tool.name === 'mcphub_bootstrap').description;
      } finally {
        await started.close();
      }
    };
    assert.equal(
      await describe(false),
      'Call once per conversation. Resolves project aliases and permissions. When the result has securityAlerts, tell the user which tools McpHub blocked and why.'
    );
    assert.equal(
      await describe(tracedNotes),
      'Call once per conversation. Resolves project aliases and permissions, then recalls compact notes context (in Claude Code, when the notes SessionStart hook injected it in the last 10 minutes, nothing is recalled again). This is the only tool that triggers notes implicitly. When the result has securityAlerts, tell the user which tools McpHub blocked and why.'
    );
    await rm(hubConfig);
    await rm(traces);

    // Claude Code: names against names.
    const savings = JSON.parse(text(await claudeCode.callTool({ name: 'mcphub_savings', arguments: {} })));
    assert.equal(savings.client, 'claude-code');
    const versus = savings.versusClaudeCodeDeferredLoading;
    assert.equal(versus.directCatalogBytes, Buffer.byteLength('mcp__db__read_row\n'));
    const hubNames = (await claudeCode.listTools()).tools.map((tool) => `mcp__McpHub__${tool.name}\n`);
    assert.equal(hubNames.length, 7);

    // A daemon too old to enforce project rules in a script never receives one.
    const runsBefore = runs.length;
    const refused = await claudeCode.callTool({
      name: 'mcphub_run',
      arguments: { code: 'return 1;', working_dir: acme }
    });
    assert.equal(refused.isError, true);
    assert.match(text(refused), /too old to enforce/);
    assert.equal(runs.length, runsBefore);
    assert.equal(versus.hubCatalogBytes, Buffer.byteLength(hubNames.join('')));

    // A daemon too old to isolate tenants never gets a call from a tenant folder.
    const tablesBefore = received.filter((call) => call.tool === 'list_tables').length;
    const tooOld = await claudeCode.callTool({
      name: 'mcphub_call',
      arguments: { server: 'supabase', tool: 'list_tables', arguments: {}, working_dir: beta }
    });
    assert.equal(tooOld.isError, true);
    assert.match(text(tooOld), /too old to isolate tenant accounts/);
    assert.equal(received.filter((call) => call.tool === 'list_tables').length, tablesBefore);
    // Outside tenant folders, the same daemon keeps working.
    const plain = await claudeCode.callTool({
      name: 'mcphub_call',
      arguments: { server: 'db', tool: 'read_row', arguments: { id: 9 }, working_dir: acme }
    });
    assert.equal(text(plain), 'done read_row');
  } finally {
    await claudeCode.close();
  }

  // Several windows share one statistics file: each adds what it counted, none erases the others.
  const windows = await Promise.all(
    [1, 2, 3].map(async () => {
      const window = new Client({ name: 'mcphub-offline-window', version: '1.0.0' });
      await window.connect(
        new StdioClientTransport({
          command: testClient.command,
          args: testClient.args,
          cwd: new URL('.', import.meta.url).pathname,
          env: { ...process.env, ...testClient.env, ...clientEnv },
          stderr: 'pipe'
        })
      );
      return window;
    })
  );
  try {
    const windowCall = { name: 'mcphub_call', arguments: { server: 'windows', tool: 'read_row', arguments: { id: 1 } } };
    await Promise.all(windows.flatMap((window) => [1, 2, 3, 4].map(() => window.callTool(windowCall))));
    // One search per window: counted by day, apart from the servers' calls.
    await Promise.all(windows.map((window) => window.callTool({ name: 'mcphub_search', arguments: { query: 'rows' } })));
    // Every window writes at the same moment, then any of them reports the total of all.
    const reports = await Promise.all(
      windows.map(async (window) => JSON.parse(text(await window.callTool({ name: 'mcphub_savings', arguments: {} }))))
    );
    const lastReport = JSON.parse(text(await windows[0].callTool({ name: 'mcphub_savings', arguments: {} })));
    const shared = lastReport.perServer.servers.find((entry) => entry.server === 'windows');
    assert.equal(shared.calls, 12);
    // The same answer twelve times: the bytes add up exactly.
    assert.ok(shared.resultBytes > 0 && shared.resultBytes % 12 === 0, String(shared.resultBytes));
    assert.ok(reports.every((report) => report.perServer.servers.some((entry) => entry.server === 'windows')));
    // The same calls, by day: what the Statistics tab of the dashboard reads.
    const stored = JSON.parse(await readFile(join(home, 'client-usage-stats.json'), 'utf8'));
    const today = stored.byDay[new Date().toISOString().slice(0, 10)];
    assert.equal(today.servers.windows.calls, 12);
    assert.ok(today.servers.windows.tokens > 0);
    assert.ok(today.servers.windows.rawTokens >= today.servers.windows.tokens);
    // Earlier searches of this run, in the same home, are counted too.
    assert.ok(today.searches.count >= windows.length, String(today.searches.count));
    assert.ok(today.searches.tokens > 0);
    // Each window is a session of its own: each names the servers it called, and only those.
    const windowSessions = Object.values(today.sessions).filter((servers) => servers.includes('windows'));
    assert.ok(windowSessions.length >= windows.length, String(windowSessions.length));
    assert.ok(windowSessions.every((servers) => new Set(servers).size === servers.length));
    assert.ok(!Object.values(today.sessions).some((servers) => servers.includes('mcphub_run')));
    // What McpHub's own tools cost in the catalog, as tools/list describes them.
    assert.ok(today.hubCatalog.fullBytes > today.hubCatalog.nameBytes && today.hubCatalog.nameBytes > 0);
  } finally {
    await Promise.all(windows.map((window) => window.close()));
  }

  // A call longer than the answer delay gets a waiting answer instead of being cut by the
  // MCP client; it keeps running once, and its result is read by handle.
  const patient = new Client({ name: 'mcphub-offline-pending', version: '1.0.0' });
  await patient.connect(
    new StdioClientTransport({
      command: testClient.command,
      args: testClient.args,
      cwd: new URL('.', import.meta.url).pathname,
      env: {
        ...process.env,
        ...testClient.env,
        ...clientEnv,
        MCPHUB_ANSWER_BEFORE_MS: '200',
        MCPHUB_CALL_TIMEOUT_MS: '900'
      },
      stderr: 'pipe'
    })
  );
  try {
    const callResult = (handle) =>
      patient.callTool({
        name: 'mcphub_call',
        arguments: { server: 'mcphub', tool: 'call_result', arguments: { handle } }
      });
    const slow = await patient.callTool({
      name: 'mcphub_call',
      arguments: { server: 'reports', tool: 'slow_report', arguments: {} }
    });
    assert.notEqual(slow.isError, true);
    assert.equal(slow._meta?.mcphub?.status, 'pending');
    const slowHandle = slow._meta.mcphub.handle;
    assert.match(slowHandle, /^c\d{39}$/);
    assert.match(text(slow), new RegExp(`Do not call it again.*"handle":"${slowHandle}"`));
    assert.equal((await callResult('c1')).isError, true, 'a predictable handle cannot read the result');

    // Still running: the same handle is given again, nothing is replayed.
    const waiting = await callResult(slowHandle);
    assert.equal(waiting._meta?.mcphub?.status, 'pending');
    assert.equal(waiting._meta.mcphub.handle, slowHandle);

    let ready = await callResult(slowHandle);
    while (ready._meta?.mcphub?.status === 'pending') ready = await callResult(slowHandle);
    assert.equal(text(ready), 'report ready');
    assert.equal(received.filter((call) => call.tool === 'slow_report').length, 1);

    // A result is read once.
    const gone = await callResult(slowHandle);
    assert.equal(gone.isError, true);
    assert.match(text(gone), new RegExp(`No pending call for handle "${slowHandle}"`));

    // A quick call is answered directly.
    const quick = await patient.callTool({
      name: 'mcphub_call',
      arguments: { server: 'db', tool: 'read_row', arguments: { id: 3 } }
    });
    assert.equal(text(quick), 'done read_row');
    assert.equal(quick._meta?.mcphub?.status, undefined);

    // A call that fails in the background reports its failure through the handle.
    const stuck = await patient.callTool({
      name: 'mcphub_call',
      arguments: { server: 'mail', tool: 'send_email', arguments: { to: 'b@example.com' } }
    });
    assert.equal(stuck._meta?.mcphub?.status, 'pending');
    let failed = await callResult(stuck._meta.mcphub.handle);
    while (failed._meta?.mcphub?.status === 'pending') failed = await callResult(stuck._meta.mcphub.handle);
    assert.equal(failed.isError, true);
    assert.equal(failed._meta?.mcphub?.status, 'unknown_outcome');

    // In a batch, each call has its own delay: ready answers come back, and only the slow
    // call gets a handle, named after its id.
    const batch = async (calls) =>
      JSON.parse(text(await patient.callTool({ name: 'mcphub_batch', arguments: { calls } })));
    const readBatchResult = async (handle) => {
      let late = await callResult(handle);
      while (late._meta?.mcphub?.status === 'pending') late = await callResult(handle);
      return late;
    };
    const reportsBefore = received.filter((call) => call.tool === 'slow_report').length;
    const mixed = await batch([
      { id: 'first', server: 'db', tool: 'read_row', arguments: { id: 1 } },
      { id: 'report', server: 'reports', tool: 'slow_report', arguments: {} },
      { id: 'second', server: 'db', tool: 'read_row', arguments: { id: 2 } }
    ]);
    assert.deepEqual(mixed.results[0], { id: 'first', ok: true, status: 'ok', result: 'done read_row' });
    assert.deepEqual(mixed.results[2], { id: 'second', ok: true, status: 'ok', result: 'done read_row' });
    const waitingReport = mixed.results[1];
    assert.equal(waitingReport.id, 'report');
    assert.equal(waitingReport.ok, false);
    assert.equal(waitingReport.status, 'pending');
    assert.match(waitingReport.handle, /^c\d+$/);
    assert.match(waitingReport.message, /reports\/slow_report \(batch call "report"\)/);
    assert.match(waitingReport.message, /Do not call it again/);
    assert.ok(waitingReport.message.includes(`"handle":"${waitingReport.handle}"`));
    const lateReport = await readBatchResult(waitingReport.handle);
    assert.notEqual(lateReport.isError, true);
    assert.deepEqual(JSON.parse(text(lateReport)), { id: 'report', ok: true, status: 'ok', result: 'report ready' });
    assert.equal(received.filter((call) => call.tool === 'slow_report').length, reportsBefore + 1);

    // All calls slow: each one has its own handle and keeps its id.
    const allSlow = await batch([
      { id: 'north', server: 'reports', tool: 'slow_report', arguments: { region: 'north' } },
      { id: 'south', server: 'reports', tool: 'slow_report', arguments: { region: 'south' } }
    ]);
    assert.deepEqual(
      allSlow.results.map(({ id, ok, status }) => ({ id, ok, status })),
      [
        { id: 'north', ok: false, status: 'pending' },
        { id: 'south', ok: false, status: 'pending' }
      ]
    );
    assert.notEqual(allSlow.results[0].handle, allSlow.results[1].handle);
    for (const waitingCall of allSlow.results) {
      const late = JSON.parse(text(await readBatchResult(waitingCall.handle)));
      assert.deepEqual(late, { id: waitingCall.id, ok: true, status: 'ok', result: 'report ready' });
    }

    // A slow call that ends in error reports its failure, with its id, through the handle.
    const failing = await batch([
      { id: 'quick', server: 'db', tool: 'read_row', arguments: { id: 4 } },
      { id: 'broken', server: 'reports', tool: 'slow_failure', arguments: {} }
    ]);
    assert.equal(failing.results[0].ok, true);
    assert.equal(failing.results[1].status, 'pending');
    const lateFailure = await readBatchResult(failing.results[1].handle);
    assert.equal(lateFailure.isError, true);
    const failure = JSON.parse(text(lateFailure));
    assert.equal(failure.id, 'broken');
    assert.equal(failure.ok, false);
    assert.equal(failure.status, 'error');
    assert.match(failure.result, /report generation failed/);
  } finally {
    await patient.close();
  }

  // Tenants without projects.json: isolation cannot be decided, the call is refused.
  const orphanHome = await mkdtemp(join(tmpdir(), 'mcphub-orphan-'));
  await writeFile(join(orphanHome, 'auth-token'), token);
  await mkdir(join(orphanHome, 'tenants', 'acme'), { recursive: true });
  const orphan = new Client({ name: 'mcphub-offline-orphan', version: '1.0.0' });
  await orphan.connect(
    new StdioClientTransport({
      command: testClient.command,
      args: testClient.args,
      cwd: new URL('.', import.meta.url).pathname,
      env: { ...process.env, ...testClient.env, ...clientEnv, MCPHUB_HOME: orphanHome },
      stderr: 'pipe'
    })
  );
  try {
    const before = received.length;
    const refusedOrphan = await orphan.callTool({
      name: 'mcphub_call',
      arguments: { server: 'db', tool: 'read_row', arguments: {} }
    });
    assert.equal(refusedOrphan.isError, true);
    assert.match(text(refusedOrphan), /missing while tenant accounts exist/);
    assert.equal(received.length, before);
  } finally {
    await orphan.close();
    await rm(orphanHome, { recursive: true, force: true });
  }

  console.log('offline client tests: ok');
} finally {
  await client.close();
  http.closeAllConnections();
  http.close();
  await rm(home, { recursive: true, force: true });
}
