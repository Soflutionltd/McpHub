// Run with node --test tests/dashboard-shell.test.mjs. No browser, login or network required.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const asset = name => readFileSync(new URL('../static/' + name, import.meta.url), 'utf8');
const html = asset('dashboard.html');
const shell = asset('shell.js');

function dashboard() {
  const page = {
    MCPHUB_SESSION: null,
    matchMedia: () => ({ matches: false }),
    document: { addEventListener() {}, getElementById() { return null } },
    count: n => String(n),
    esc: text => String(text),
    plural: (number, noun) => number + ' ' + noun + (number === 1 ? '' : 's'),
    tokenAlerts: [],
  };
  runInNewContext(shell, page, {filename: 'shell.js'});
  return page;
}

test('existing handlers and the navigation shell cannot shadow each other', () => {
  const functions = source => [...source.matchAll(/^(?:async )?function (\w+)\(/gm)].map(match => match[1]);
  const existing = new Set(functions(html));
  assert.deepEqual(functions(shell).filter(name => existing.has(name)), []);
  const labels = [...html.matchAll(/<button[^>]*data-view="(\w+)"[^>]*aria-label="([^"]+)"/g)];
  const page = dashboard();
  assert.equal(labels.length, 15);
  assert.deepEqual(labels.map(([, view]) => view), [
    'overview', 'catalogue', 'servers', 'library', 'tools', 'skills', 'rules', 'subagents',
    'plugins', 'enforced', 'clients', 'remote', 'stats', 'logs', 'settings',
  ]);
  for (const [, view, label] of labels) {
    assert.equal(runInNewContext('hubLabels[' + JSON.stringify(view) + ']', page), label);
  }
  assert.equal(page.agentDisplayName({id: 'copilot'}), 'GitHub Copilot');
  assert.equal(page.agentDisplayName({id: 'windsurf'}), 'Windsurf');
});

test('the per-agent delivery details render and stay open across refreshes', () => {
  const page = dashboard();
  const state = html.match(/^let toolPending=.*;$/m)[0];
  const delivery = html.slice(html.indexOf('const RECEIVE_KIND='), html.indexOf('function contextReport('));
  runInNewContext(state + '\n' + delivery, page);
  const agents = [{name: 'Demo', contents: [{kind: 'skills', state: 'documented'}]}];
  const initial = page.receivesHtml({}, agents);
  assert.match(initial, /<details /);
  assert.match(initial, /Demo/);
  assert.match(initial, /Written/);
  runInNewContext('receivesOpen=true', page);
  assert.match(page.receivesHtml({}, agents), /<details open /);
});

test('a cached or disabled tool is not proof of a healthy process', () => {
  const { serverState, serverIssue } = dashboard();
  const cached = {status:'cached', command:'example'};
  assert.equal(serverState(cached), 'indexed');
  assert.equal(serverState({...cached,running:false}), 'asleep');
  assert.equal(serverState({...cached,running:true}), 'running');
  assert.equal(serverState({...cached,error:'invalid_grant'}), 'failed');
  assert.equal(serverState({...cached,disabled:true,error:'old'}), 'disabled');
  assert.equal(serverState({status:'uncached'}), 'pending');
  assert.equal(serverIssue({error:'invalid_grant',oauth:{capable:true}})[2], 'oauth');
  assert.equal(serverIssue({error:'refuse l\'authentification',keys:[{}]})[2], 'token');
  assert.equal(serverIssue({error:'403 SITE_GRANT_OR_SUBSCRIPTION_REQUIRED',oauth:{capable:true}})[2], 'review');
});

test('a repeated observation of the same sync does not inflate the incident count', () => {
  const page = dashboard();
  const state = {sync_health:{last_attempt:60,errors:['Claude Code executable not found']}};
  page.syncIssues(state);
  page.syncIssues(state);
  assert.equal(page.openItems().length,1);
  assert.equal(page.openItems()[0].occurrences,1);
  state.sync_health.last_attempt=90;
  page.syncIssues(state);
  const issue=page.openItems()[0];
  assert.equal(issue.occurrences,2);
  assert.equal(issue.first,60);
  assert.equal(issue.last,90);
  assert.equal(issue.action,'binary');
  page.sourceState('Guardrails',false,'test failure');
  assert.equal(page.openItems()[0].critical,true);
  page.syncIssues({sync_health:{errors:[],skipped:0}});
  assert.equal(page.openItems().length,1);
  page.sourceState('Guardrails',true);
  assert.equal(page.openItems().length,0);
});

test('diagnostic text removes credential and URL values', () => {
  const {safeDetail}=dashboard();
  const text=safeDetail('Bearer example-value password=example-value https://example.invalid/?access_token=example-value');
  assert.ok(!text.includes('example-value'));
});

test('old log lines never become incident identifiers or markup', () => {
  const page = dashboard();
  page.syncIssues({sync_errors:['time sync error: unexpected example-private-value']});
  assert.equal(page.openItems().length,1);
  assert.ok(!JSON.stringify(page.openItems()).includes('example-private-value'));
});

test('a later login cannot be stopped by a slow response to the first one', async () => {
  const page = dashboard();
  const panel = {open:true,closest:()=>true};
  page.document.getElementById = () => panel;
  page.URL = URL;
  page.sessionRefused = false;
  const timers = new Map();
  let next = 0;
  page.setInterval = fn => {timers.set(++next, fn);return next};
  page.clearInterval = id => timers.delete(id);
  let deliver;
  page.api = async method => method === 'POST'
    ? {attempt:next + 1,url:'https://example.invalid/login'}
    : new Promise(resolve => {deliver=resolve});
  const login = html.slice(html.indexOf('async function hubOauth(name)'),html.indexOf('function clientBrowserSelect'));
  runInNewContext('let hubOauthPoll=null;'+login,page);
  await page.hubOauth('first');
  const pending = timers.get(1)();
  await page.hubOauth('second');
  deliver({servers:[{name:'first',oauth:{attempt:1,outcome:'failed'}}]});
  await pending;
  assert.deepEqual([...timers.keys()],[2]);
});

test('saving one executable leaves a second draft and its focus alone', async () => {
  const page = dashboard();
  const draft = {value: '/draft/second'};
  const saved = {id: 'first', name: 'First', state: 'found', manual: '/saved/first'};
  const row = {
    dataset: {cli: saved.id}, isConnected: true, contains: () => false,
    querySelector: tag => tag === 'input' ? {value: saved.manual} : {},
  };
  row.parentElement = {children: [row, draft]};
  page.document.activeElement = draft;
  page.document.getElementById = () => ({set innerHTML(value) { draft.value = value; }});
  page.agentsSend = async () => ({agents: [saved, {id: 'second', name: 'Second'}]});
  page.notify = () => {};
  await page.binaryAction({closest: () => row}, 'save');
  assert.match(row.outerHTML, /value="\/saved\/first"/);
  assert.equal(draft.value, '/draft/second');
  assert.equal(page.document.activeElement, draft);
});
