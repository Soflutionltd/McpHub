// Run from the root of a built Rocketwright test checkout with an isolated headless browser.
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
import { resolve } from 'node:path';
const fixture = file => import(pathToFileURL(resolve('test', file)));
const { startFixture } = await fixture('fixture.mjs');
const { connect, refOf } = await fixture('helpers.mjs');
const site = await startFixture();
async function run(mcp, grouped) {
  let calls = 0, bytes = 0;
  const call = async (name, args) => {
    const reply = await mcp.call(name, args);
    calls++;
    bytes += Buffer.byteLength(reply);
    return reply;
  };
  const started = performance.now();
  const text = await call('fl_open', { url: site.url + '/search', text: 0 });
  const tab = /Tab (t\d+)/.exec(text)[1];
  try {
    const ref = refOf(text, /Search the shop/);
    const actions = [{ do: 'fill', ref, value: 'tickets' }, { do: 'press', ref, key: 'Enter' },
      { do: 'wait', text: 'Results for tickets' }];
    let result;
    if (grouped) {
      result = await call('fl_act', { tab, actions });
    } else {
      for (const action of actions) {
        result = await call('fl_act', { tab, actions: [action], snapshot: action.do === 'wait' });
      }
    }
    assert.match(result, /Results for tickets/);
    return { calls, bytes, ms: Math.round(performance.now() - started) };
  } finally { await mcp.call('fl_close', { tab }); }
}
try {
  for (const cold of [true, false]) {
    const warm = cold ? undefined : await connect();
    const results = [[], []];
    try {
      if (warm) await run(warm, false);
      for (let i = 0; i < 30; i++) {
        for (const mode of i % 2 ? [1, 0] : [0, 1]) {
          const mcp = warm ?? await connect();
          try { results[mode].push(await run(mcp, mode)); }
          finally { if (cold) await mcp.client.close(); }
        }
      }
      for (const [mode, rows] of results.entries()) {
        const q = (field, p) => rows.map(row => row[field]).sort((a,b) => a-b)[Math.ceil(rows.length*p)-1];
        console.log(JSON.stringify({cold, grouped: !!mode, passed: rows.length, calls: q('calls', .5),
          bytes: q('bytes', .5), medianMs: q('ms', .5), p95Ms: q('ms', .95)}));
      }
    } finally { await warm?.client.close(); }
  }
} finally { site.server.close(); }
