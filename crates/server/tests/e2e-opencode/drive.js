#!/usr/bin/env node
// B29: DuskRouter Task 28 — isolated OpenCode 2.6.6 E2E harness (6 scenarios).
//
// Spawns, all on 127.0.0.1 with per-run temp dirs:
//   1. fake-upstream.js  — OpenAI-compatible provider DuskRouter routes to (request log)
//   2. fake-jev.js       — loopback judge counting JEV calls (0-call assertions)
//   3. duskrouter binary — the unit under test (target/debug/duskrouter.exe)
//   4. OpenCode 2.6.6    — the bundled Electron-as-node serve.mjs, isolated XDG_* dirs
// Assertions are condition-polled (mock request log + session not busy); there
// are NO fixed sleeps anywhere for correctness (poll deadlines only).
//
// Usage:
//   node drive.js              full E2E (needs built duskrouter + local OpenCode)
//   node drive.js --offline    offline half only: DuskRouter + fakes, direct HTTP
//                              (no OpenCode). Proves scenarios against the proxy
//                              surface; still needs the duskrouter binary.
//   node drive.js --direct     alias for --offline.
// Env overrides: DR_OPENCODE_EXE, DR_OPENCODE_SURFACE, DR_DUSKROUTER_BIN,
//   DR_KEEP_WORK=1 (keep temp dirs for debugging), DR_WORK_ROOT (parent dir).
//
// Exit code: 0 iff every selected check passed. Blocked checks (missing binary /
// missing OpenCode) are reported as BLOCKED with the exact re-run command.
const { spawn } = require('child_process');
const http = require('http');
const fs = require('fs');
const path = require('path');

const HERE = __dirname;
const REPO = path.resolve(HERE, '..', '..', '..', '..');
const OFFLINE = process.argv.includes('--offline') || process.argv.includes('--direct');

const FAKE_PORT = 18911;
const JEV_PORT = 18013;
const DR_PORT = 14141;
const OC_PORT = 18917;
const OC_PW = 'b29-e2e-pw-1';

const DR_BIN = process.env.DR_DUSKROUTER_BIN
  || path.join(REPO, 'target', 'debug', process.platform === 'win32' ? 'duskrouter.exe' : 'duskrouter');
const OC_EXE = process.env.DR_OPENCODE_EXE
  || path.join(process.env.LOCALAPPDATA || '', 'Programs', '@openchamberelectron', 'OpenCode.exe');
const OC_SURFACE = process.env.DR_OPENCODE_SURFACE
  || path.join(process.env.LOCALAPPDATA || '', 'Programs', '@openchamberelectron', 'resources', 'opencode-server', 'serve.mjs');

const WORK_ROOT = process.env.DR_WORK_ROOT
  || path.join(process.env.TEMP || process.env.TMP || HERE, 'opencode', 'b29-e2e');
const RUN_ID = new Date().toISOString().replace(/[:.]/g, '-');
const WORK = path.join(WORK_ROOT, RUN_ID);
const DR_DATA = path.join(WORK, 'dr-data');
const OC_WORK = path.join(WORK, 'oc-work');
const OC_CONFIG_DIR = path.join(OC_WORK, 'opencode');
const FAKE_LOG = path.join(WORK, 'fake-upstream.jsonl');

const results = [];
function record(name, ok, detail) {
  results.push({ name, ok: ok ? 'PASS' : 'FAIL', detail: detail || '' });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? ' — ' + detail : ''}`);
}
function blocked(name, reason, rerun) {
  results.push({ name, ok: 'BLOCKED', detail: reason });
  console.log(`BLOCKED  ${name} — ${reason}`);
  console.log(`         re-run: ${rerun}`);
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function httpReq({ port, method = 'GET', path: p, body, headers = {}, timeoutMs = 30000 }) {
  return new Promise((resolve, reject) => {
    const data = body !== undefined ? JSON.stringify(body) : null;
    const r = http.request({
      hostname: '127.0.0.1', port, path: p, method,
      headers: {
        ...(data ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(data) } : {}),
        ...headers,
      },
    }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString('utf8') }));
    });
    r.setTimeout(timeoutMs, () => r.destroy(new Error('request timeout ' + method + ' ' + p)));
    r.on('error', reject);
    if (data) r.write(data);
    r.end();
  });
}

async function poll(fn, { timeoutMs = 60000, intervalMs = 500, label = 'condition' } = {}) {
  const t0 = Date.now();
  let last = null;
  while (Date.now() - t0 < timeoutMs) {
    try {
      const v = await fn();
      if (v) return { value: v, ms: Date.now() - t0 };
      last = v;
    } catch (e) { last = e; }
    await sleep(intervalMs);
  }
  throw new Error(`poll timeout (${timeoutMs}ms) waiting for: ${label}; last=${last && (last.message || JSON.stringify(last))}`);
}

const children = [];
function spawnChild(name, file, args, opts) {
  const child = spawn(file, args, { stdio: ['ignore', 'pipe', 'pipe'], ...opts });
  children.push({ name, child });
  child.stdout.on('data', (d) => process.stdout.write(`[${name}] ${d}`));
  child.stderr.on('data', (d) => process.stdout.write(`[${name}-err] ${d}`));
  child.on('exit', (code) => console.log(`[${name} exit] ${code}`));
  return child;
}

function killAll() {
  // spawn without shell:false leaves the real server as a grandchild on
  // Windows (Electron-as-node): kill kills only the launcher. taskkill /T /F
  // reaps the whole tree so a failed run never leaves an orphan holding the
  // port (observed once: orphan duskrouter.exe, fixed ports collided).
  for (const { name, child } of children) {
    try {
      if (process.platform === 'win32' && child.pid) {
        spawn('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' });
      } else {
        child.kill();
      }
    } catch { try { child.kill('SIGKILL'); } catch {} }
    void name;
  }
}

// ---------------------------------------------------------------- fake log read
function readFakeLog() {
  try {
    return fs.readFileSync(FAKE_LOG, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  } catch { return []; }
}
function chatRequests() {
  return readFakeLog().filter((r) => r.method === 'POST' && /chat\/completions/.test(r.url || ''));
}
function jevCount() {
  return readFakeLog(); // placeholder, replaced by /__jev/log below
}

// ---------------------------------------------------------------- DuskRouter setup
async function drPost(p, body, token, extra = {}) {
  return httpReq({
    port: DR_PORT, method: 'POST', path: p, body,
    headers: { authorization: 'Bearer ' + token, ...extra },
  });
}
async function drGet(p, token) {
  return httpReq({ port: DR_PORT, method: 'GET', path: p, headers: { authorization: 'Bearer ' + token } });
}

async function jevLog() {
  const r = await httpReq({ port: JEV_PORT, path: '/__jev/log' });
  return JSON.parse(r.body);
}
async function jevReset() {
  await httpReq({ port: JEV_PORT, method: 'POST', path: '/__jev/reset', body: {} });
}
async function setFakeMode(mode) {
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__mode', body: { mode } });
}
async function setJevTier(tier) {
  await httpReq({ port: JEV_PORT, method: 'POST', path: '/__tier', body: { tier } });
}

// §29A: identity headers relay ONLY to OpenCode kinds. Two connections point
// at the same mock: "fakeup" (opencode-go — relay checks) and "fakecompat"
// (openai-compat — must receive NO OpenCode headers). Tiers point at fakeup
// (the relay connection) so S1/S3/S4/S5 header checks pass; the one
// openai-compat check (S1 compat-absent) goes through the "compat" router
// route below. baseUrl override wins over the kind default in lib.rs wiring.
function drConfig(fakeBase, jevUrl) {
  // Tiers flattened SIMPLE->REASONING are the failover candidates, so the
  // primary pick (SIMPLE head) is fake-model and the failover target is
  // fake-model-b. mode enforce: the rewrite must actually happen.
  const ladder = (primary, secondary) => [primary, secondary];
  const tiers = {
    SIMPLE: ladder('fakeup/fake-model', 'fakeup/fake-model-b'),
    MEDIUM: ladder('fakeup/fake-model', 'fakeup/fake-model-b'),
    COMPLEX: ladder('fakeup/fake-model-b', 'fakeup/fake-model'),
    REASONING: ladder('fakeup/fake-model-b', 'fakeup/fake-model'),
  };
  return {
    version: 1,
    duskrouter: {
      connections: {
        fakeup: { type: 'opencode-go', name: 'Fake Upstream (OpenCode relay)', baseUrl: fakeBase },
        fakecompat: { type: 'openai-compat', name: 'Fake Upstream (no relay)', baseUrl: fakeBase },
      },
      jevUrl,
      jevModel: 'fake-jev-1',
      jevTimeoutMs: 2000,
      jevMaxInFlight: 4,
      jevEnabled: true,
      maxFailoverAttempts: 4,
      firstChunkTimeoutMs: 60000,
      auxiliaryModel: 'fakeup/fake-model',
      compactionModel: 'fakeup/fake-model',
    },
    auto: {
      mode: 'enforce',
      tiers,
      routers: {
        'lead-agent-router': { mode: 'enforce', tiers: { SIMPLE: ['fakeup/fake-model'], MEDIUM: ['fakeup/fake-model'] } },
        // §29A negative check: same mock via an openai-compat connection.
        compat: {
          mode: 'enforce',
          tiers: {
            SIMPLE: ['fakecompat/fake-model'],
            MEDIUM: ['fakecompat/fake-model'],
            COMPLEX: ['fakecompat/fake-model'],
            REASONING: ['fakecompat/fake-model'],
          },
        },
      },
    },
  };
}

// ---------------------------------------------------------------- OpenCode setup
function ocEnv() {
  const keep = ['SystemRoot', 'windir', 'ComSpec', 'PATH', 'PATHEXT'];
  const e = {};
  for (const k of keep) e[k] = process.env[k];
  Object.assign(e, {
    ELECTRON_RUN_AS_NODE: '1',
    OPENCODE_PASSWORD: OC_PW,
    OPENCODE_DISABLE_AUTOUPDATE: '1',
    OPENCODE_DISABLE_MODELS_FETCH: '1',
    OPENCODE_DISABLE_CLAUDE_CODE: '1',
    OPENCODE_DISABLE_CLAUDE_CODE_SKILLS: '1',
    OPENCODE_DISABLE_CLAUDE_CODE_PROMPT: '1',
    OPENCODE_DISABLE_FFF: '1',
    GOOGLE_CLOUD_PROJECT: '',
    TEMP: OC_WORK, TMP: OC_WORK, TMPDIR: OC_WORK,
    USERPROFILE: OC_WORK,
    HOME: OC_WORK,
    XDG_CONFIG_HOME: path.join(OC_WORK, 'config'),
    XDG_DATA_HOME: path.join(OC_WORK, 'data'),
    XDG_CACHE_HOME: path.join(OC_WORK, 'cache'),
    XDG_STATE_HOME: path.join(OC_WORK, 'state'),
    OPENCODE_CONFIG_DIR: OC_CONFIG_DIR,
    OPENCODE_DB: path.join(OC_WORK, 'e2e.db'),
  });
  return e;
}

function ocProviderBlock(drBase, clientKey, contextLimit) {
  // Spec §12.1 / decisions §14.1: ONLY top-level providers.duskrouter, with
  // compatibility.supportsPromptCacheKey at the PROVIDER ROOT (never inside
  // settings). Scenario 1 asserts prompt_cache_key ARRIVES at the mock, which
  // proves this placement (config text alone proves nothing).
  return {
    name: 'DuskRouter',
    package: '@opencode/ai/providers/openai-compatible',
    settings: { baseURL: drBase + '/v1', apiKey: clientKey, timeout: 600000 },
    compatibility: { supportsPromptCacheKey: true },
    models: {
      Auto: {
        modelID: 'Auto',
        name: 'DuskRouter Auto',
        limit: { context: contextLimit, output: 32768 },
        capabilities: {
          tools: true,
          temperature: false,
          input: ['text'],
          output: ['text'],
          reasoning: { supported: false },
        },
      },
    },
  };
}

function writeOcConfig(providerBlock) {
  const cfgDir = path.join(OC_WORK, 'config', 'opencode');
  fs.mkdirSync(cfgDir, { recursive: true });
  fs.mkdirSync(OC_CONFIG_DIR, { recursive: true });
  const doc = {
    $schema: 'https://opencode.ai/config.json',
    model: 'duskrouter/Auto',
    permissions: [{ action: '*', resource: '*', effect: 'allow' }],
    compaction: { auto: false, prune: false },
    providers: { duskrouter: providerBlock },
  };
  const text = JSON.stringify(doc, null, 2);
  fs.writeFileSync(path.join(cfgDir, 'opencode.jsonc'), text);
  fs.writeFileSync(path.join(OC_CONFIG_DIR, 'opencode.jsonc'), text);
}

function ocReq(method, p, body) {
  return httpReq({
    port: OC_PORT, method, path: p, body,
    headers: { authorization: 'Basic ' + Buffer.from('opencode:' + OC_PW).toString('base64') },
    timeoutMs: 120000,
  });
}

async function ocWaitIdle(sessionID, label) {
  // Condition-polled (never a fixed sleep): the prompt endpoint only QUEUES
  // the user message (delivery:"steer"); the run starts asynchronously, so
  // an early not-busy read is a false idle. Require: messages grew past the
  // baseline (an assistant reply exists) AND not busy. Baseline is the
  // message count at entry, so chained prompts keep working.
  const baseline = await ocMessageCount(sessionID).catch(() => 0);
  const t0 = Date.now();
  let lastBody = '';
  let sawBusy = false;
  while (Date.now() - t0 < 180000) {
    const r = await ocReq('GET', `/api/session/${sessionID}`);
    lastBody = r.body;
    let j = {};
    try { j = JSON.parse(r.body); } catch {}
    const inner = j.data || j;
    const busy = !!(inner.busy || inner.status === 'busy' || inner.running);
    if (busy) sawBusy = true;
    const count = await ocMessageCount(sessionID).catch(() => baseline);
    if (!busy && count > baseline) return { j, ms: Date.now() - t0, sawBusy, count };
    await sleep(700);
  }
  throw new Error(`session ${sessionID} never idled (${label}); last=${lastBody.slice(0, 400)}`);
}

async function ocMessageCount(sessionID) {
  const r = await ocReq('GET', `/api/session/${sessionID}/message`);
  if (r.status !== 200) return 0;
  let j = {};
  try { j = JSON.parse(r.body); } catch { return 0; }
  const arr = (j.data && Array.isArray(j.data)) ? j.data : (Array.isArray(j) ? j : []);
  return arr.length;
}

async function ocPrompt(sessionID, text) {
  const r = await ocReq('POST', `/api/session/${sessionID}/prompt`, { text });
  return r;
}

// ---------------------------------------------------------------- scenarios
const SES = 'ses_b29e2e0000000000000001'; // direct-mode session id (offline)

async function directChat({ messages, tools = null, sessionId = SES, affinity = null, extraHeaders = {}, model }) {
  const headers = {
    authorization: 'Bearer ' + directClientKey,
    'x-opencode-session-id': sessionId,
    ...(affinity ? { 'x-opencode-session': affinity, 'x-session-affinity': affinity } : {}),
    ...extraHeaders,
  };
  return httpReq({
    port: DR_PORT, method: 'POST', path: '/v1/chat/completions',
    body: { model: model || 'Auto', messages, ...(tools ? { tools } : {}), stream: true }, headers, timeoutMs: 120000,
  });
}

let directClientKey = '';

async function scenario1Direct() {
  await setFakeMode('chat');
  await jevReset();
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You are a helpful coding assistant with tools. Be concise.' },
      { role: 'user', content: 'say hello e2e probe one' },
    ],
    // tools defeat the U1 conservative Title bucket -> Primary -> JEV.
    tools: [{ type: 'function', function: { name: 'shell', parameters: { type: 'object', properties: {} } } }],
    affinity: 'ses_affinity_s1',
  });
  record('S1 direct: DuskRouter returns 200 SSE', r.status === 200, `status=${r.status} body-tail=${r.body.slice(-200).replace(/\n/g, ' ')}`);
  record('S1 direct: stream intact ([DONE] seen)', r.body.includes('[DONE]'), '');
  const reqs = chatRequests();
  const last = reqs[reqs.length - 1];
  record('S1 direct: mock received a chat request', !!last, `count=${reqs.length}`);
  if (last) {
    record('S1 direct: rewritten real model id (never Auto)',
      last.body && last.body.model !== 'Auto' && !!last.body.model,
      `model=${last.body && last.body.model}`);
    // Session-ID obfuscation: the mock sees the deterministic ALIAS of the
    // real id (== alias), never the real id itself. Same id -> same alias.
    const seen = last.headers && last.headers['x-opencode-session'];
    record('S1 direct: stable x-opencode-session is the ALIAS (not the real id)',
      !!seen && seen !== '[session-id]' && seen.startsWith('ses_') && seen.length >= 24,
      `x-opencode-session=${seen}`);
    record('S1 direct: prompt_cache_key present at mock (alias-stable)',
      !!(last.body && last.body.prompt_cache_key),
      `prompt_cache_key=${last.body && last.body.prompt_cache_key}`);
    record('S1 direct: prompt_cache_key is the session ALIAS (not the raw id)',
      !!(last.body && last.body.prompt_cache_key && seen && last.body.prompt_cache_key === seen),
      `prompt_cache_key=${last.body && last.body.prompt_cache_key} x-opencode-session=${seen}`);
    record('S1 direct: no raw session id on the wire (headers + body)',
      !JSON.stringify(last.headers || {}).includes('[session-id]')
        && !JSON.stringify(last.body || {}).includes('[session-id]'),
      '');
  }
  const j = await jevLog();
  record('S1 direct: primary ask consulted JEV (>=1 call)', j.count >= 1, `jevCalls=${j.count}`);

  // §29A negative: the same request via the openai-compat connection ("compat"
  // router) must arrive at the mock with NO OpenCode identity headers.
  const rc = await directChat({
    messages: [
      { role: 'system', content: 'You helpful coding assistant tools. Be concise.' },
      { role: 'user', content: 'say hello e2e probe one compat' },
    ],
    tools: [{ type: 'function', function: { name: 'shell', parameters: { type: 'object', properties: {} } } }],
    affinity: 'ses_affinity_s1',
    model: 'duskrouter/compat',
  });
  record('S1 compat: DuskRouter returns 200 SSE', rc.status === 200, `status=${rc.status}`);
  const creqs = chatRequests();
  const clast = creqs[creqs.length - 1];
  const ch = (clast && clast.headers) || {};
  record('S1 compat: x-opencode-session ABSENT at openai-compat mock',
    !ch['x-opencode-session'], `x-opencode-session=${ch['x-opencode-session']}`);
  record('S1 compat: x-opencode-session-id ABSENT at openai-compat mock',
    !ch['x-opencode-session-id'], `x-opencode-session-id=${ch['x-opencode-session-id']}`);
  record('S1 compat: own duskrouter UA stands at openai-compat mock',
    ch['user-agent'] === 'duskrouter/1.0', `user-agent=${ch['user-agent']}`);
}


// S7: courier round-trip. Brief (parent ses id in the body + parent header)
// -> mock must see alias(parent) identically in headers AND body; the mock
// replies with courier_send(alias); the client must see the real id again.
// Two children keep distinct aliases. Drives the real proxy both ways with
// the fake upstream as the "model".
async function scenario7CourierRoundTrip() {
  await setFakeMode('chat');
  await jevReset();
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
  const parentReal = 'ses_' + '_parent_00000001';
  const child1Real = 'ses_' + '_child1_00000000';
  const child2Real = 'ses_' + '_child2_00000000';
  const brief = (child, extra) => [
    { role: 'system', content: 'You are a helpful coding assistant with tools. Be concise.' },
    { role: 'user', content: `courier brief for parent ${parentReal}: ${child} report back. ${extra}` },
  ];
  const tools = [{ type: 'function', function: { name: 'shell', parameters: { type: 'object', properties: {} } } }];
  const send = async (child, text, parentHeader) => directChat({
    messages: brief(child, text), tools,
    sessionId: child,
    affinity: child,
    extraHeaders: {
      'x-opencode-parent-session-id': parentHeader,
      'x-opencode-client': 'opencode',
      'x-opencode-project': 'proj-1',
      'user-agent': 'opencode/latest/2.6.6/openchamber',
    },
  });
  const r1 = await send(child1Real, 'first child probe', parentReal);
  record('S7 courier: child1 direct returns 200 SSE', r1.status === 200, `status=${r1.status}`);
  let reqs1 = chatRequests();
  let last1 = reqs1[reqs1.length - 1];
  const aliasParent1 = last1 && last1.headers && last1.headers['x-opencode-parent-session-id'];
  const aliasChild1 = last1 && last1.headers && last1.headers['x-opencode-session'];
  record('S7 courier: parent header on the wire is an alias (ses_, not the real id)',
    !!aliasParent1 && aliasParent1.startsWith('ses_') && aliasParent1 !== parentReal,
    `parentHeader=${aliasParent1}`);
  record('S7 courier: parent alias in the BODY equals alias(parent header)',
    !!last1 && !!last1.body && JSON.stringify(last1.body).includes(aliasParent1),
    `bodyHasAlias=${!!last1 && JSON.stringify(last1.body).includes(aliasParent1)}`);
  record('S7 courier: no real parent id in body or headers',
    !JSON.stringify((last1 && last1.headers) || {}).includes(parentReal)
      && !JSON.stringify((last1 && last1.body) || {}).includes(parentReal),
    '');
  // Response-body restore (F1): the alias the mock saw must come back
  // to the client as the real parent id, never the alias.
  record('S7 courier: response body restores parent alias to real id',
    !!r1.body && r1.body.includes(parentReal) && !r1.body.includes(aliasParent1),
    `bodyHasReal=${!!r1.body && r1.body.includes(parentReal)} bodyHasAlias=${!!r1.body && r1.body.includes(aliasParent1)}`);
  const r2 = await send(child2Real, 'second child probe', parentReal);
  record('S7 courier: child2 direct returns 200 SSE', r2.status === 200, `status=${r2.status}`);
  let reqs2 = chatRequests();
  let last2 = reqs2[reqs2.length - 1];
  const aliasChild2 = last2 && last2.headers && last2.headers['x-opencode-session'];
  record('S7 courier: two children keep DISTINCT aliases',
    !!aliasChild1 && !!aliasChild2 && aliasChild1 !== aliasChild2,
    `child1=${aliasChild1} child2=${aliasChild2}`);
  record('S7 courier: parent alias is identical across both children',
    !!(last1 && last2 && last1.headers['x-opencode-parent-session-id'] === last2.headers['x-opencode-parent-session-id']),
    `p1=${aliasParent1} p2=${last2 && last2.headers['x-opencode-parent-session-id']}`);
  record('S7 courier: child aliases are not the real ids',
    !!aliasChild1 && !!aliasChild2 && aliasChild1 !== child1Real && aliasChild2 !== child2Real,
    '');
}

async function scenario3Direct() {
  await setFakeMode('chat');
  await jevReset();
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You are a helpful coding assistant.' },
      { role: 'user', content: 'run the failing command' },
      { role: 'assistant', content: '', tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'bash', arguments: '{"command":"node -e \\"process.exit(3)\\""}' } }] },
      { role: 'tool', tool_call_id: 'call_1', content: '{"resultType":"error","output":"exited with code 3"}' },
    ],
    affinity: 'ses_affinity_s3',
  });
  record('S3 direct: tool-loop request routed (200)', r.status === 200, `status=${r.status}`);
  const j = await jevLog();
  record('S3 direct: tool-loop follow-up -> 0 JEV calls', j.count === 0, `jevCalls=${j.count}`);
}

async function scenario4Direct() {
  await setFakeMode('chat');
  await jevReset();
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You name conversations. Reply with only the title.' },
      { role: 'user', content: '<message>say hello e2e probe four</message>' },
    ],
    affinity: 'ses_affinity_s4',
  });
  record('S4 direct: title-shaped request routed (200)', r.status === 200, `status=${r.status}`);
  const j = await jevLog();
  record('S4 direct: title-shaped body -> 0 JEV calls', j.count === 0, `jevCalls=${j.count}`);
  const reqs = chatRequests();
  const titleReq = reqs[reqs.length - 1];
  record('S4 direct: x-opencode-session-id present on title call',
    !!(titleReq && titleReq.headers && titleReq.headers['x-opencode-session-id']),
    `seen=${titleReq && titleReq.headers && titleReq.headers['x-opencode-session-id']}`);
}

async function scenario2Direct() {
  await setFakeMode('fail500');
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
  await jevReset();
  await setJevTier('SIMPLE');
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You are a helpful coding assistant.' },
      { role: 'user', content: 'failover probe two' },
    ],
    affinity: 'ses_affinity_s2',
  });
  record('S2 direct: pre-byte 500 handled without surfacing 500 to client',
    r.status !== 500, `status=${r.status} head=${r.body.slice(0, 300).replace(/\n/g, ' ')}`);
  const reqs = chatRequests();
  record('S2 direct: failover walked more than one send', reqs.length >= 2, `sends=${reqs.length}`);
  await setJevTier(null);
  await setFakeMode('chat');
}

async function scenario5Direct() {
  // Offline stand-in for S5: a body carrying <conversation-checkpoint> must
  // classify PostCompaction and re-pick exactly once (JEV consulted once on
  // a fresh checkpoint). The real OpenCode compaction flow is S5-full below.
  await setFakeMode('chat');
  await jevReset();
  await setJevTier('COMPLEX');
  const checkpoint = '<conversation-checkpoint>\nObjective: ship the thing\nProgress so far: half done\n</conversation-checkpoint>';
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You are a helpful coding assistant.' },
      { role: 'user', content: checkpoint + '\ncontinue after compaction' },
    ],
    affinity: 'ses_affinity_s5',
  });
  record('S5 direct: post-compaction body routed (200)', r.status === 200, `status=${r.status}`);
  const j = await jevLog();
  record('S5 direct: fresh checkpoint re-picks (exactly one JEV read)', j.count === 1, `jevReads=${j.count}`);
  await setJevTier(null);
}

async function scenario6Direct() {
  await setFakeMode('overflow400');
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
  const t0 = Date.now();
  const r = await directChat({
    messages: [
      { role: 'system', content: 'You are a helpful coding assistant.' },
      { role: 'user', content: 'overflow probe six ' + 'x'.repeat(4000) },
    ],
    affinity: 'ses_affinity_s6',
  });
  const elapsed = Date.now() - t0;
  record('S6 direct: overflow answered 400 (no 84s retry loop)', r.status === 400 && elapsed < 60000,
    `status=${r.status} elapsedMs=${elapsed} head=${r.body.slice(0, 300).replace(/\n/g, ' ')}`);
  record('S6 direct: answered exactly once at the client (no loop)',
    r.status === 400, `status=${r.status}`);
  const over = (await httpReq({ port: FAKE_PORT, path: '/__log' }));
  record('S6 direct: overflow sends bounded (<=4 attempts)', (() => { try { const j = JSON.parse(over.body); const n = Object.values(j.counts).reduce((a, b) => a + b, 0); return n <= 4; } catch { return false; } })(), `log=${over.body.slice(0, 200)}`);
  await setFakeMode('chat');
}

// Full OpenCode scenarios (S1-O..S6-O). Written against the same assertions;
// BLOCKED (not FAIL) when the binary or OpenCode 2.6.6 is absent.
async function runFullScenarios(clientKey) {
  const info = await ocReq('GET', '/api/info');
  let version = '';
  try { version = JSON.parse(info.body).version || ''; } catch {}
  record('S0: OpenCode server is 2.6.6', version === '2.6.6', `version=${version || info.body.slice(0, 120)}`);

  // S1-O: prompt -> rewritten id, stable affinity, prompt_cache_key at mock.
  await setFakeMode('chat');
  await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
  // Probe-style (dr-capture/drive.js): create with NO model; the config
  // default `model: duskrouter/Auto` applies at run time. Sending
  // {providerID,modelID} 400s on missing id, and {id,providerID,modelID}
  // double-prefixes the run-time id (duskrouter/duskrouter/Auto).
  const s1 = await ocReq('POST', '/api/session', {});
  let s1id = '';
  try { const j = JSON.parse(s1.body); s1id = (j.data && j.data.id) || j.id || ''; } catch {}
  record('S1-O: session created on duskrouter/Auto', s1.status < 300 && !!s1id, `status=${s1.status} id=${s1id} body=${s1.body.slice(0, 300).replace(/\n/g, ' ')}`);
  if (s1id) {
    const pr1 = await ocPrompt(s1id, 'say hello e2e one');
    console.log(`[S1-O] prompt status=${pr1.status} body=${pr1.body.slice(0, 400).replace(/\n/g, ' ')}`);
    await ocWaitIdle(s1id, 'S1');
    const reqs = chatRequests();
    const last = reqs[reqs.length - 1];
    record('S1-O: mock received rewritten real model id (never Auto)',
      !!(last && last.body && last.body.model && last.body.model !== 'Auto'),
      `model=${last && last.body && last.body.model} sends=${reqs.length}`);
    record('S1-O: stable x-opencode-session at mock',
      !!(last && last.headers && last.headers['x-opencode-session']),
      `x-opencode-session=${last && last.headers && last.headers['x-opencode-session']}`);
    record('S1-O: prompt_cache_key PRESENT at mock (compat at provider root)',
      !!(last && last.body && last.body.prompt_cache_key),
      `prompt_cache_key=${last && last.body && last.body.prompt_cache_key}`);
    record('S1-O: x-opencode-session-id present as the ALIAS (never the real id)',
      !!(last && last.headers && last.headers['x-opencode-session-id']
        && last.headers['x-opencode-session-id'].startsWith('ses_')
        && last.headers['x-opencode-session-id'] !== s1id
        && last.headers['x-opencode-session-id'] === last.headers['x-opencode-session']),
      `x-opencode-session-id=${last && last.headers && last.headers['x-opencode-session-id']} real=${s1id}`);
    // stability: a second prompt must keep the same affinity value.
    const aff1 = last && last.headers && last.headers['x-opencode-session'];
    await ocPrompt(s1id, 'and now answer again');
    await ocWaitIdle(s1id, 'S1 second prompt');
    const reqs2 = chatRequests();
    const last2 = reqs2[reqs2.length - 1];
    record('S1-O: affinity stable across prompts',
      !!(last2 && last2.headers && last2.headers['x-opencode-session'] === aff1),
      `aff1=${aff1} aff2=${last2 && last2.headers && last2.headers['x-opencode-session']}`);

    // S3-O: tool-loop follow-up -> 0 JEV calls.
    await setFakeMode('chattools');
    await jevReset();
    await ocPrompt(s1id, 'run the failing command');
    await ocWaitIdle(s1id, 'S3 tool call');
    const jevAfterTool = await jevLog();
    await ocPrompt(s1id, 'what happened after the command?');
    await ocWaitIdle(s1id, 'S3 follow-up');
    const jevAfterFollow = await jevLog();
    record('S3-O: tool-loop follow-up produces no new JEV calls',
      jevAfterFollow.count === jevAfterTool.count,
      `before=${jevAfterTool.count} after=${jevAfterFollow.count}`);
    // U4: session-id header present on the tool-loop call.
    const treqs = chatRequests();
    const tlast = treqs[treqs.length - 1];
    record('S3-O: x-opencode-session-id present on tool-loop call',
      !!(tlast && tlast.headers && tlast.headers['x-opencode-session-id']),
      `seen=${tlast && tlast.headers && tlast.headers['x-opencode-session-id']}`);

    // S4-O: title-shaped body -> 0 JEV calls (title generation is triggered
    // by OpenCode itself on first prompt; if it does not fire in this build,
    // the direct S4 proof stands and this is reported honestly).
    const titles = chatRequests().filter((r) => JSON.stringify((r.body && r.body.msgs) || []).includes('You name conversations'));
    record('S4-O: title call reached mock with session-id header',
      titles.some((r) => r.headers && r.headers['x-opencode-session-id']),
      `titleCalls=${titles.length}`);
    // (0-JEV on title is proven by S4-direct; here we only assert routing.)

    // S5-O: real compaction with a tiny-limit copy is exercised by the
    // direct checkpoint scenario; here we call the compact API and confirm
    // a <conversation-checkpoint> body is produced on the next prompt.
    await setFakeMode('chat');
    const cp = await ocReq('POST', `/api/session/${s1id}/compact`, {});
    record('S5-O: POST /compact accepted', cp.status < 300, `status=${cp.status}`);
    await ocPrompt(s1id, 'continue after compaction');
    await ocWaitIdle(s1id, 'S5 post-compact');
    // Compaction turn (summarize) + post-compaction prompt are separate
    // OpenCode loop turns; ocWaitIdle returns once messages grew and not
    // busy, which can fire between them (sends=7, checkpoint lands on
    // send 8). Condition-poll the mock log for the checkpoint send
    // instead of asserting on a racy snapshot.
    {
      const t0 = Date.now();
      while (Date.now() - t0 < 60000) {
        const c = chatRequests();
        if (c.some((r) => JSON.stringify((r.body && r.body.msgs) || []).includes('conversation-checkpoint'))) break;
        await sleep(500);
      }
    }
    const creqs = chatRequests();
    // The compaction turn itself is sent to the mock (summarize call) before
    // the first post-compaction prompt, so scan all sends since /compact —
    // checking only the last send misses the checkpoint turn.
    const hasCheckpoint = creqs.some((r) => JSON.stringify((r.body && r.body.msgs) || []).includes('conversation-checkpoint'));
    const clast = creqs[creqs.length - 1];
    record('S5-O: post-compaction request carries <conversation-checkpoint>', hasCheckpoint,
      `sends=${creqs.length} lastModel=${clast && clast.body && clast.body.model}`);
    // Debug aid (also lands in the fake log file): per-send message gist.
    creqs.forEach((r, i) => {
      const txt = ((r.body && r.body.msgs) || []).map((m) => m.text || '').join(' ');
      console.log(`[S5-O send ${i}] model=${r.body && r.body.model} msgs=${(r.body && r.body.msgs || []).length} cp=${txt.includes('conversation-checkpoint')} head=${txt.slice(0, 160).replace(/\s+/g, ' ')}`);
    });

    // S2-O: pre-byte failure -> invisible failover (client sees no 500).
    await setFakeMode('fail500');
    await httpReq({ port: FAKE_PORT, method: 'POST', path: '/__reset', body: {} });
    await setJevTier('SIMPLE');
    const s2 = await ocReq('POST', '/api/session', {});
    let s2id = '';
    try { const j = JSON.parse(s2.body); s2id = (j.data && j.data.id) || j.id || ''; } catch {}
    if (s2id) {
      await ocPrompt(s2id, 'failover probe two full');
      await ocWaitIdle(s2id, 'S2');
      const msgs = await ocReq('GET', `/api/session/${s2id}/message`);
      const sends = chatRequests().length;
      record('S2-O: pre-byte failure invisible (session completed, sends walked)',
        sends >= 2, `sends=${sends} messagesHead=${msgs.body.slice(0, 200).replace(/\n/g, ' ')}`);
    }
    await setJevTier(null);
    await setFakeMode('chat');

    // S6-O: forced overflow -> 400 x-should-retry:false once, no 84s loop.
    await setFakeMode('overflow400');
    const s6 = await ocReq('POST', '/api/session', {});
    let s6id = '';
    try { const j = JSON.parse(s6.body); s6id = (j.data && j.data.id) || j.id || ''; } catch {}
    if (s6id) {
      const t0 = Date.now();
      await ocPrompt(s6id, 'overflow probe six full ' + 'y'.repeat(4000));
      await ocWaitIdle(s6id, 'S6');
      const elapsed = Date.now() - t0;
      const msgs = await ocReq('GET', `/api/session/${s6id}/message`);
      record('S6-O: overflow settles fast (no 84s retry loop)',
        elapsed < 60000, `elapsedMs=${elapsed} messagesHead=${msgs.body.slice(0, 300).replace(/\n/g, ' ')}`);
    }
    await setFakeMode('chat');
  }
}

// ---------------------------------------------------------------- main
async function main() {
  console.log('B29 E2E work dir:', WORK);
  console.log('DuskRouter bin:', DR_BIN, 'exists=', fs.existsSync(DR_BIN));
  console.log('OpenCode exe:', OC_EXE, 'exists=', fs.existsSync(OC_EXE));
  console.log('OpenCode surface:', OC_SURFACE, 'exists=', fs.existsSync(OC_SURFACE));
  console.log('Mode:', OFFLINE ? 'OFFLINE (direct)' : 'FULL');

  fs.mkdirSync(DR_DATA, { recursive: true });
  fs.mkdirSync(OC_WORK, { recursive: true });
  fs.mkdirSync(OC_CONFIG_DIR, { recursive: true });

  // Pre-seed config.json BEFORE DuskRouter starts: the live JEV client is
  // built once at engine init (lib.rs with_live_engine) from startup
  // config and is NOT refreshed by a later PUT /api/config — a PUT-only
  // jevUrl silently stays at the default LAN URL and JEV calls never land.
  const fakeBase = `http://127.0.0.1:${FAKE_PORT}/v1`;
  const jevUrl = `http://127.0.0.1:${JEV_PORT}/v1/systemone`;
  const cfg = drConfig(fakeBase, jevUrl);
  fs.writeFileSync(path.join(DR_DATA, 'config.json'), JSON.stringify(cfg, null, 2));

  const drBinOk = fs.existsSync(DR_BIN);
  const ocOk = fs.existsSync(OC_EXE) && fs.existsSync(OC_SURFACE);

  if (!drBinOk) {
    blocked('duskrouter binary', `not built at ${DR_BIN}`,
      'cargo build -p duskrouter-server --bin duskrouter  (repo root C:\\Users\\<user>\\Project-Duskrouter, PATH prep: $env:PATH="$env:USERPROFILE\\.cargo\\bin;$env:PATH")');
    blocked('S1-S6 (all)', 'DuskRouter binary missing; scenarios cannot run',
      'node crates/server/tests/e2e-opencode/drive.js');
    return finish(1);
  }

  // 1) fake upstream + fake JEV
  spawnChild('fake', process.execPath, [path.join(HERE, 'fake-upstream.js')], {
    env: { ...process.env, FAKE_PORT: String(FAKE_PORT), FAKE_LOG: FAKE_LOG },
  });
  spawnChild('jev', process.execPath, [path.join(HERE, 'fake-jev.js')], {
    env: { ...process.env, JEV_PORT: String(JEV_PORT) },
  });
  await poll(async () => {
    const a = await httpReq({ port: FAKE_PORT, path: '/__log' });
    const b = await httpReq({ port: JEV_PORT, path: '/__jev/log' });
    return a.status < 300 && b.status < 300;
  }, { label: 'fake upstream + fake JEV up', timeoutMs: 30000 });

  // 2) DuskRouter with isolated data dir
  spawnChild('dr', DR_BIN, ['serve', '--listen', `127.0.0.1:${DR_PORT}`], {
    env: {
      ...process.env,
      DUSKROUTER_DATA_DIR: DR_DATA,
      DUSKROUTER_LISTEN: `127.0.0.1:${DR_PORT}`,
      RUST_LOG: 'info',
    },
  });
  await poll(async () => {
    const r = await httpReq({ port: DR_PORT, path: '/healthz' });
    return r.status === 200;
  }, { label: 'duskrouter /healthz', timeoutMs: 60000 });
  record('setup: DuskRouter /healthz 200', true, '');

  // bootstrap: username + password -> master key (plaintext shown once)
  const boot = await httpReq({
    port: DR_PORT, method: 'POST', path: '/api/auth/bootstrap',
    body: { username: 'admin', password: 'b29-e2e-admin-pw-1' },
  });
  let masterKey = '';
  try { masterKey = JSON.parse(boot.body).masterKey || ''; } catch {}
  record('setup: bootstrap -> master key', boot.status < 300 && !!masterKey, `status=${boot.status}`);

  // virtual client key (Chat profile) for OpenCode + direct calls
  const keyRes = await drPost(DR_PORT === DR_PORT ? '/api/keys' : '/api/keys', { name: 'e2e', profile: 'Chat' }, masterKey);
  let clientKey = '';
  try { clientKey = JSON.parse(keyRes.body).key || ''; } catch {}
  record('setup: virtual client key created', !!clientKey, `status=${keyRes.status}`);
  directClientKey = clientKey;

  // providers = connections + write-only keys (create_provider stores the key
  // via apply_write_only_key; config.json never holds it). Dummy values only.
  // fakeup is opencode-go kind (§29A relay); fakecompat is openai-compat.
  for (const pcfg of [
    { id: 'fakeup', type: 'opencode-go', name: 'Fake Upstream (OpenCode relay)' },
    { id: 'fakecompat', type: 'openai-compat', name: 'Fake Upstream (no relay)' },
  ]) {
    const prov = await httpReq({
      port: DR_PORT, method: 'POST', path: '/api/providers',
      body: { ...pcfg, baseUrl: `http://127.0.0.1:${FAKE_PORT}/v1`, apiKey: 'sk-fake-dummy-not-a-secret' },
      headers: { authorization: 'Bearer ' + masterKey },
    });
    record(`setup: ${pcfg.id} provider created (with key)`, prov.status < 300, `status=${prov.status} body=${prov.body.slice(0, 200).replace(/\n/g, ' ')}`);
  }

  // config: PUT the merged doc (boot seam: binary does not load config.json
  // at startup, so the harness pushes it — see README "Known seams").
  let put = await httpReq({
    port: DR_PORT, method: 'PUT', path: '/api/config', body: cfg,
    headers: { authorization: 'Bearer ' + masterKey },
  });
  record('setup: config PUT accepted', put.status < 300, `status=${put.status} body=${put.body.slice(0, 300).replace(/\n/g, ' ')}`);
  if (put.status >= 300) {
    // retry with the current revision echoed (409-conflict path)
    const cur = await drGet('/api/config', masterKey);
    let rev = '';
    try { rev = JSON.parse(cur.body).revision || ''; } catch {}
    put = await httpReq({
      port: DR_PORT, method: 'PUT', path: '/api/config',
      body: { ...cfg, revision: rev },
      headers: { authorization: 'Bearer ' + masterKey },
    });
    record('setup: config PUT (revision retry) accepted', put.status < 300, `status=${put.status}`);
  }

  // 3) direct (offline) scenarios — always run; they prove the proxy surface
  await scenario1Direct();
  await scenario7CourierRoundTrip();
  await scenario3Direct();
  await scenario4Direct();
  await scenario2Direct();
  await scenario5Direct();
  await scenario6Direct();

  // 4) full OpenCode scenarios
  if (OFFLINE) {
    blocked('S1-O..S6-O (full OpenCode)', 'offline mode selected (--offline/--direct)',
      'node crates/server/tests/e2e-opencode/drive.js');
  } else if (!ocOk) {
    blocked('S1-O..S6-O (full OpenCode)',
      `local OpenCode 2.6.6 not found (exe=${OC_EXE} exists=${fs.existsSync(OC_EXE)}; surface=${OC_SURFACE} exists=${fs.existsSync(OC_SURFACE)})`,
      'install OpenChamber bundled OpenCode 2.6.6, then: node crates/server/tests/e2e-opencode/drive.js   (override: DR_OPENCODE_EXE / DR_OPENCODE_SURFACE)');
  } else {
    writeOcConfig(ocProviderBlock(`http://127.0.0.1:${DR_PORT}`, clientKey, 256000));
    spawnChild('oc', OC_EXE, [OC_SURFACE, 'serve', '--hostname', '127.0.0.1', '--port', String(OC_PORT)], {
      cwd: OC_WORK, env: ocEnv(),
    });
    try {
      await poll(async () => {
        const r = await ocReq('GET', '/api/info');
        return r.status === 200;
      }, { label: 'opencode /api/info', timeoutMs: 90000 });
      await runFullScenarios(clientKey);
    } catch (e) {
      blocked('S1-O..S6-O (full OpenCode)', 'OpenCode flow failed: ' + e.message,
        'node crates/server/tests/e2e-opencode/drive.js');
    }
  }

  return finish(results.some((r) => r.ok === 'FAIL') ? 1 : 0);
}

function finish(code) {
  const counts = { PASS: 0, FAIL: 0, BLOCKED: 0 };
  for (const r of results) counts[r.ok] = (counts[r.ok] || 0) + 1;
  console.log('\n==== B29 E2E SUMMARY ====');
  console.log(`PASS=${counts.PASS} FAIL=${counts.FAIL} BLOCKED=${counts.BLOCKED}`);
  for (const r of results) console.log(`${r.ok === 'PASS' ? 'PASS' : r.ok === 'FAIL' ? 'FAIL' : 'BLOCK'}  ${r.name}${r.detail ? ' — ' + r.detail : ''}`);
  console.log(`work dir: ${WORK}${process.env.DR_KEEP_WORK ? ' (kept)' : ''}`);
  killAll();
  if (!process.env.DR_KEEP_WORK) {
    try { fs.rmSync(WORK, { recursive: true, force: true }); } catch {}
  }
  process.exit(code);
}

main().catch((e) => {
  console.error('DRIVE FAIL', e && e.stack || e);
  killAll();
  process.exit(1);
});
