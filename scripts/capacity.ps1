<#
.SYNOPSIS
  DuskRouter frontier capacity bench: large payloads, heavy concurrency,
  load balancing between two upstreams.

.DESCRIPTION
  Builds/starts DuskRouter (release binary, temp data dir) against TWO
  loopback mock upstreams that record per-model hit counts and can add
  real artificial latency / slow streaming delays, then sweeps:

    A) payload size at fixed concurrency (direct vs via paired index-wise)
    B) concurrency at fixed payload size (direct vs via paired index-wise)
    C) load-balancing distribution across 2 same-tier upstreams
       (distinct sessions AND pinned same-session), with x-duskrouter-model
       header capture + mock hit counts
    D) held-body pressure: slow upstream (2s delay before first delta) so
       frozen bodies stay held while many large requests are in flight

  Body padding uses an ignored JSON `metadata.pad` field so the context-fit
  gate (message text chars/4) does not reject large bodies. The single-body
  ceiling (413) is verified separately at sizes straddling 32 MiB.

  Percentages are nearest-rank over sorted samples. Failing cells are
  recorded with status counts + first error body; nothing is fabricated.

.PARAMETER PayloadsMiB     Comma list, default "0.05,1,2,4,8"
.PARAMETER Concurrencies   Comma list, default "32,64,128,256,512"
.PARAMETER LbRequests      Requests for the load-balance cell, default 64
.PARAMETER SkipBuild       Reuse target\release\duskrouter.exe

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\capacity.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\capacity.ps1 -SkipBuild -PayloadsMiB "1,4" -Concurrencies "64,128"
#>
[CmdletBinding()]
param(
  [switch]$SkipBuild,
  [string]$PayloadsMiB = "0.05,1,2,4,8",
  [string]$Concurrencies = "32,64,128,256,512",
  [int]$LbRequests = 64
)

$ErrorActionPreference = 'Stop'
$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

function Free-Port {
  $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
  $l.Start(); $p = $l.LocalEndpoint.Port; $l.Stop(); $p
}

Write-Host "== DuskRouter frontier capacity bench =="
Write-Host "repo: $Repo  cores: $([Environment]::ProcessorCount)  host: $env:COMPUTERNAME"
$rustc = (& rustc --version 2>&1 | Out-String).Trim()
$cargo = (& cargo --version 2>&1 | Out-String).Trim()
$nodeV = (& node --version 2>&1 | Out-String).Trim()
$dockerV = (& docker --version 2>&1 | Out-String).Trim()
Write-Host "rustc: $rustc`ncargo: $cargo`nnode: $nodeV`ndocker: $dockerV"

$bin = Join-Path $Repo 'target\release\duskrouter.exe'
if (-not $SkipBuild -or -not (Test-Path $bin)) {
  Write-Host "`ncargo build --release -p duskrouter-server ..."
  Push-Location $Repo
  try {
    $buildOut = (& cargo build --release -p duskrouter-server 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) { Write-Host $buildOut; throw "cargo build failed (exit $LASTEXITCODE)" }
    Write-Host "build ok"
  } finally { Pop-Location }
}
if (-not (Test-Path $bin)) { throw "release binary missing: $bin" }
$binSize = (Get-Item $bin).Length
Write-Host "binary: $bin ($binSize bytes)"

$payloadList = @($PayloadsMiB -split ',' | ForEach-Object { [double]($_.Trim()) })
$concList = @($Concurrencies -split ',' | ForEach-Object { [int]($_.Trim()) })

$work = Join-Path $env:TEMP ("duskrouter-capacity-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
$dataDir = Join-Path $work 'data'
New-Item -ItemType Directory -Force $dataDir | Out-Null
$mockAPort = Free-Port
$mockBPort = Free-Port
$darkPort = Free-Port
Write-Host "workdir: $work`nmockA=$mockAPort mockB=$mockBPort DUSKROUTER=$darkPort"

$mockScript = Join-Path $work 'mock-upstream.mjs'
@'
import http from 'node:http';
const port = Number(process.env.MOCK_PORT || 0);
const label = process.env.MOCK_LABEL || 'mock';
const counts = { chat: 0, models: 0, jev: 0, other: 0 };
const byModel = {};
let delayMs = 0;        // artificial latency before responding (ms)
let streamDelayMs = 0;  // delay between SSE deltas (ms) - holds bodies open
function sendJson(res, status, obj) {
  const text = JSON.stringify(obj);
  res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) });
  res.end(text);
}
function sseChunk(model, delta, finish) {
  return `data: ${JSON.stringify({ id: 'chatcmpl-cap', object: 'chat.completion.chunk', created: 1, model, choices: [{ index: 0, delta, finish_reason: finish ?? null }] })}\n\n`;
}
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://127.0.0.1');
  let body = '';
  req.on('data', c => { body += c.toString('utf8'); });
  req.on('end', async () => {
    let parsed = null;
    try { parsed = JSON.parse(body); } catch {}
    if (url.pathname === '/__stats') { sendJson(res, 200, { label, counts, byModel, delayMs, streamDelayMs }); return; }
    if (url.pathname === '/__reset') { counts.chat = 0; counts.models = 0; counts.jev = 0; counts.other = 0; for (const k of Object.keys(byModel)) delete byModel[k]; sendJson(res, 200, { ok: true }); return; }
    if (url.pathname === '/__delay') {
      delayMs = Number(url.searchParams.get('ms') || 0);
      streamDelayMs = Number(url.searchParams.get('streamMs') || 0);
      sendJson(res, 200, { ok: true, delayMs, streamDelayMs }); return;
    }
    if (url.pathname === '/jev' && req.method === 'POST') {
      counts.jev += 1;
      if (delayMs) await sleep(delayMs);
      sendJson(res, 200, { answers: { tier: { choice: 'MEDIUM', probabilities: { SIMPLE: 0.1, MEDIUM: 0.8, COMPLEX: 0.05, REASONING: 0.05 } }, struggle: { noul: 0.1 } } });
      return;
    }
    if (url.pathname === '/v1/models' && req.method === 'GET') {
      counts.models += 1;
      sendJson(res, 200, { object: 'list', data: [{ id: 'shared-m', object: 'model', created: 1, owned_by: 'cap' }] });
      return;
    }
    if (url.pathname === '/v1/chat/completions' && req.method === 'POST') {
      counts.chat += 1;
      const model = (parsed && typeof parsed.model === 'string' && parsed.model) || 'shared-m';
      const bare = model.includes('/') ? model.split('/').pop() : model;
      byModel[bare] = (byModel[bare] || 0) + 1;
      if (delayMs) await sleep(delayMs);
      if (parsed && parsed.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
        for (const p of [
          sseChunk(bare, { role: 'assistant' }),
          sseChunk(bare, { content: 'hello ' }),
          sseChunk(bare, { content: 'world' }),
          `data: ${JSON.stringify({ id: 'chatcmpl-cap', object: 'chat.completion.chunk', created: 1, model: bare, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } })}\n\n`,
          'data: [DONE]\n\n',
        ]) {
          res.write(p);
          if (streamDelayMs) await sleep(streamDelayMs);
        }
        res.end();
        return;
      }
      sendJson(res, 200, { id: 'chatcmpl-cap', object: 'chat.completion', created: 1, model: bare, choices: [{ index: 0, message: { role: 'assistant', content: 'hello world' }, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } });
      return;
    }
    counts.other += 1;
    sendJson(res, 404, { error: { message: 'not found' } });
  });
});
server.listen(port, '127.0.0.1', () => console.log(`mock-${label} listening ${server.address().port}`));
'@ | Set-Content -Encoding UTF8 $mockScript

$harness = Join-Path $work 'harness.mjs'
@'
import fs from 'node:fs';
const [darkPort, mockAPort, mockBPort] = process.argv.slice(2, 5).map(Number);
const payloadsMiB = (process.argv[5] || '').split(',').map(Number);
const concurrencies = (process.argv[6] || '').split(',').map(Number);
const lbRequests = Number(process.argv[7] || 64);
const outPath = process.argv[8];
const base = `http://127.0.0.1:${darkPort}`;
const mockA = `http://127.0.0.1:${mockAPort}`;
const mockB = `http://127.0.0.1:${mockBPort}`;
const master = fs.readFileSync(process.env.CAP_MASTER_FILE, 'utf8').trim();
const H = { 'content-type': 'application/json', authorization: `Bearer ${master}` };
const sorted = (a) => [...a].sort((x, y) => x - y);
function pct(a, p) {
  if (!a.length) return null;
  const s = sorted(a);
  const rank = Math.ceil((p / 100) * s.length);
  return s[Math.max(0, Math.min(s.length - 1, rank - 1))];
}
function summarize(a) {
  return a.length ? { n: a.length, p50: pct(a, 50), p95: pct(a, 95), p99: pct(a, 99), min: Math.min(...a), max: Math.max(...a) } : { n: 0, p50: null, p95: null, p99: null, min: null, max: null };
}
async function fetchJson(url, opts) { const r = await fetch(url, opts); return r.json(); }
async function statsOf(m) { return fetchJson(`${m}/__stats`); }
async function resetMock(m) { await fetch(`${m}/__reset`); }
async function setDelay(m, ms, streamMs) {
  await fetch(`${m}/__delay?ms=${ms}&streamMs=${streamMs || 0}`);
}
// Padding in ignored metadata so context-fit (message text) does not reject.
function paddedBody(totalBytes, { stream = true, session = null } = {}) {
  const skeleton = (n) => JSON.stringify({
    model: 'Auto', stream,
    messages: [{ role: 'user', content: 'hi' }],
    metadata: { pad: 'x'.repeat(n) },
    tools: [{ type: 'function', function: { name: 'shell', parameters: {} } }],
  });
  const cur = Buffer.byteLength(skeleton(0));
  const body = skeleton(Math.max(0, totalBytes - cur));
  return body;
}
function directBody(totalBytes) {
  const skeleton = (n) => JSON.stringify({
    model: 'conna/shared-m', stream: true,
    messages: [{ role: 'user', content: 'hi' }],
    metadata: { pad: 'x'.repeat(n) },
  });
  const cur = Buffer.byteLength(skeleton(0));
  return skeleton(Math.max(0, totalBytes - cur));
}
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
// One streamed request; measures TTFT (start -> first content payload),
// full duration, status, served-model headers, first error body.
async function streamOnce(url, bodyStr, headers, collectHeaders = true) {
  const t0 = performance.now();
  const resp = await fetch(url, { method: 'POST', headers, body: bodyStr });
  if (!resp.ok) {
    const text = await resp.text().catch(() => '');
    return { ok: false, status: resp.status, ttft: performance.now() - t0, dur: performance.now() - t0, head: text.slice(0, 300), modelHdr: null, tierHdr: null };
  }
  const modelHdr = collectHeaders ? resp.headers.get('x-duskrouter-model') : null;
  const tierHdr = collectHeaders ? resp.headers.get('x-duskrouter-tier') : null;
  const reader = resp.body.getReader();
  const decoder = new TextDecoder();
  let buf = '';
  let ttft = null;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buf += decoder.decode(value, { stream: true });
    let nl;
    while ((nl = buf.indexOf('\n\n')) >= 0) {
      const frame = buf.slice(0, nl);
      buf = buf.slice(nl + 2);
      const line = frame.split('\n').find((l) => l.startsWith('data:'));
      if (!line) continue;
      const payload = line.slice(5).trim();
      if (payload === '[DONE]') continue;
      try {
        const j = JSON.parse(payload);
        const d = j?.choices?.[0]?.delta;
        if (d && (d.content !== undefined && d.content !== null && d.content !== '')) { if (ttft === null) ttft = performance.now() - t0; }
      } catch {}
    }
  }
  const end = performance.now();
  return { ok: true, status: resp.status, ttft: ttft ?? (end - t0), dur: end - t0, head: null, modelHdr, tierHdr };
}
function statusCounts(results) {
  const c = {};
  for (const r of results) c[r.status] = (c[r.status] || 0) + 1;
  return c;
}
function firstError(results) {
  const r = results.find((x) => !x.ok);
  return r ? { status: r.status, head: r.head } : null;
}
async function runCell({ url, bodyStr, headersFor, n }) {
  const t0 = performance.now();
  const results = await Promise.all(Array.from({ length: n }, (_, i) => streamOnce(url, bodyStr, headersFor(i))));
  const wall = performance.now() - t0;
  const ok = results.filter((r) => r.ok);
  return {
    n, ok: ok.length, fail: n - ok.length,
    statuses: statusCounts(results),
    ttft: summarize(ok.map((r) => r.ttft)),
    dur: summarize(ok.map((r) => r.dur)),
    wallMs: wall,
    rps: wall > 0 ? (ok.length / (wall / 1000)) : null,
    firstError: firstError(results),
    results,
  };
}
function strip(cell) {
  const { results, ...rest } = cell;
  return rest;
}
function paired(viaTtft, directTtft) {
  if (!viaTtft.length || viaTtft.length !== directTtft.length) return null;
  return summarize(viaTtft.map((v, i) => v - directTtft[i]));
}

const results = { payloadsMiB, concurrencies, lbRequests, cells: {}, lb: {}, held: {}, probes: {} };
const smallMiB = payloadsMiB[0] ?? 0.05;
const smallBytes = Math.round(smallMiB * 1024 * 1024);
const conc0 = concurrencies[0] ?? 32;

// ---------- single-body ceiling probes (non-streaming, invalid-JSON padding) ----------
for (const [name, bytes] of [['at31MiB', 31 * 1024 * 1024], ['at32MiB', 32 * 1024 * 1024], ['over33MiB', 33 * 1024 * 1024]]) {
  const bodyStr = paddedBody(bytes, { stream: false });
  const r = await streamOnce(`${base}/v1/chat/completions`, bodyStr, { ...H, 'x-opencode-session-id': `ses_cap_probe_${name}` });
  results.probes[name] = { bytes: Buffer.byteLength(bodyStr), ok: r.ok, status: r.status, head: r.head, durMs: r.dur };
}

// ---------- A: payload sweep at conc0 (direct vs via, distinct sessions) ----------
for (const mib of payloadsMiB) {
  const bytes = Math.round(mib * 1024 * 1024);
  const viaBody = paddedBody(bytes);
  const dirBody = directBody(bytes);
  await resetMock(mockA); await resetMock(mockB);
  const direct = await runCell({
    url: `${mockA}/v1/chat/completions`, bodyStr: dirBody,
    headersFor: () => ({ 'content-type': 'application/json' }), n: conc0,
  });
  const directStats = await statsOf(mockA);
  await resetMock(mockA); await resetMock(mockB);
  const via = await runCell({
    url: `${base}/v1/chat/completions`, bodyStr: viaBody,
    headersFor: (i) => ({ ...H, 'x-opencode-session-id': `ses_cap_pay_${mib}_${i}` }), n: conc0,
  });
  const statsA = await statsOf(mockA); const statsB = await statsOf(mockB);
  results.cells[`payload_${mib}MiB_c${conc0}`] = {
    payloadMiB: mib, bodyBytes: Buffer.byteLength(viaBody), concurrency: conc0,
    direct: strip(direct), directMock: directStats.counts,
    via: strip(via), overhead: paired(via.results.filter(r=>r.ok).map(r=>r.ttft), direct.results.filter(r=>r.ok).map(r=>r.ttft)),
    mockA: statsA.counts, mockB: statsB.counts, byModelA: statsA.byModel, byModelB: statsB.byModel,
  };
  console.log(`A payload ${mib}MiB c=${conc0}: via ok=${via.ok}/${conc0} ttftP50=${results.cells[`payload_${mib}MiB_c${conc0}`].via.ttft.p50} directP50=${direct.ttft.p50} statuses=${JSON.stringify(via.statuses)}`);
}

// ---------- B: concurrency sweep at smallest payload ----------
for (const c of concurrencies) {
  const viaBody = paddedBody(smallBytes);
  const dirBody = directBody(smallBytes);
  await resetMock(mockA); await resetMock(mockB);
  const direct = await runCell({
    url: `${mockA}/v1/chat/completions`, bodyStr: dirBody,
    headersFor: () => ({ 'content-type': 'application/json' }), n: c,
  });
  const directStats = await statsOf(mockA);
  await resetMock(mockA); await resetMock(mockB);
  const via = await runCell({
    url: `${base}/v1/chat/completions`, bodyStr: viaBody,
    headersFor: (i) => ({ ...H, 'x-opencode-session-id': `ses_cap_conc_${c}_${i}` }), n: c,
  });
  const statsA = await statsOf(mockA); const statsB = await statsOf(mockB);
  results.cells[`conc_c${c}`] = {
    payloadMiB: smallMiB, bodyBytes: Buffer.byteLength(viaBody), concurrency: c,
    direct: strip(direct), directMock: directStats.counts,
    via: strip(via), overhead: paired(via.results.filter(r=>r.ok).map(r=>r.ttft), direct.results.filter(r=>r.ok).map(r=>r.ttft)),
    mockA: statsA.counts, mockB: statsB.counts, byModelA: statsA.byModel, byModelB: statsB.byModel,
  };
  console.log(`B conc c=${c}: via ok=${via.ok}/${c} ttftP50=${results.cells[`conc_c${c}`].via.ttft.p50} directP50=${direct.ttft.p50} statuses=${JSON.stringify(via.statuses)}`);
}

// ---------- C: load balancing across 2 upstreams, same tier ----------
{
  const bodyStr = paddedBody(64 * 1024);
  // distinct sessions
  await resetMock(mockA); await resetMock(mockB);
  const distinct = await runCell({
    url: `${base}/v1/chat/completions`, bodyStr,
    headersFor: (i) => ({ ...H, 'x-opencode-session-id': `ses_cap_lb_dist_${i}` }), n: lbRequests,
  });
  const hdrs = {};
  for (const r of distinct.results) { const k = r.modelHdr || '(none)'; hdrs[k] = (hdrs[k] || 0) + 1; }
  const sA = await statsOf(mockA); const sB = await statsOf(mockB);
  results.lb.distinctSessions = {
    n: lbRequests, ok: distinct.ok, statuses: distinct.statuses,
    ttft: distinct.ttft, servedHeaderCounts: hdrs,
    mockA: sA.counts, mockB: sB.counts, byModelA: sA.byModel, byModelB: sB.byModel,
    firstError: distinct.firstError,
  };
  // pinned same session
  await resetMock(mockA); await resetMock(mockB);
  const pinned = await runCell({
    url: `${base}/v1/chat/completions`, bodyStr,
    headersFor: () => ({ ...H, 'x-opencode-session-id': 'ses_cap_lb_same' }), n: lbRequests,
  });
  const hdrs2 = {};
  for (const r of pinned.results) { const k = r.modelHdr || '(none)'; hdrs2[k] = (hdrs2[k] || 0) + 1; }
  const sA2 = await statsOf(mockA); const sB2 = await statsOf(mockB);
  results.lb.pinnedSession = {
    n: lbRequests, ok: pinned.ok, statuses: pinned.statuses,
    ttft: pinned.ttft, servedHeaderCounts: hdrs2,
    mockA: sA2.counts, mockB: sB2.counts, byModelA: sA2.byModel, byModelB: sB2.byModel,
    firstError: pinned.firstError,
  };
  console.log(`C lb distinct: headers=${JSON.stringify(hdrs)} A=${sA.counts.chat} B=${sB.counts.chat}`);
  console.log(`C lb pinned: headers=${JSON.stringify(hdrs2)} A=${sA2.counts.chat} B=${sB2.counts.chat}`);
}

// ---------- D: held-body pressure (slow upstream holds frozen bodies) ----------
for (const [name, mib, n, delay] of [['slow4MiBx32', 4, 32, 2000], ['slow8MiBx64', 8, 64, 3000]]) {
  await setDelay(mockA, delay, 0); await setDelay(mockB, delay, 0);
  const bodyStr = paddedBody(Math.round(mib * 1024 * 1024));
  await resetMock(mockA); await resetMock(mockB);
  const via = await runCell({
    url: `${base}/v1/chat/completions`, bodyStr,
    headersFor: (i) => ({ ...H, 'x-opencode-session-id': `ses_cap_held_${name}_${i}` }), n,
  });
  const sA = await statsOf(mockA); const sB = await statsOf(mockB);
  results.held[name] = {
    payloadMiB: mib, concurrency: n, upstreamDelayMs: delay,
    ok: via.ok, statuses: via.statuses, ttft: via.ttft, dur: via.dur, wallMs: via.wallMs,
    mockA: sA.counts, mockB: sB.counts, firstError: via.firstError,
  };
  console.log(`D held ${name}: ok=${via.ok}/${n} statuses=${JSON.stringify(via.statuses)} wall=${Math.round(via.wallMs)}ms firstError=${JSON.stringify(via.firstError)}`);
  await setDelay(mockA, 0, 0); await setDelay(mockB, 0, 0);
  await sleep(500);
}

fs.writeFileSync(outPath, JSON.stringify(results, null, 2));
console.log('capacity harness done');
'@ | Set-Content -Encoding UTF8 $harness

$mockProcA = $null; $mockProcB = $null; $darkProc = $null; $gateJob = $null
try {
  $env:MOCK_PORT = "$mockAPort"; $env:MOCK_LABEL = "A"
  $mockProcA = Start-Process node -ArgumentList $mockScript -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'mockA-out.log') -RedirectStandardError (Join-Path $work 'mockA-err.log')
  $env:MOCK_PORT = "$mockBPort"; $env:MOCK_LABEL = "B"
  $mockProcB = Start-Process node -ArgumentList $mockScript -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'mockB-out.log') -RedirectStandardError (Join-Path $work 'mockB-err.log')

  for ($i = 0; $i -lt 40; $i++) {
    try { $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$mockAPort/__stats" -TimeoutSec 2; $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$mockBPort/__stats" -TimeoutSec 2; break } catch { Start-Sleep -Milliseconds 250 }
  }

  # DuskRouter config: two connections, tiers list both MEDIUM siblings
  # (conna/shared-m first, connb/shared-m second) for the LB cells.
  $drCfg = @{
    connections = @{
      conna = @{ type = 'openai-compat'; baseUrl = "http://127.0.0.1:$mockAPort" }
      connb = @{ type = 'openai-compat'; baseUrl = "http://127.0.0.1:$mockBPort" }
    }
    maxFailoverAttempts = 4; firstChunkTimeoutMs = 60000
    jevUrl = "http://127.0.0.1:$mockAPort/jev"; jevEnabled = $false; jevModel = 'bench-mock'
    jevTimeoutMs = 2000; jevMaxInFlight = 1
    auxiliaryModel = 'conna/shared-m'; compactionModel = 'conna/shared-m'
  }
  $cfg = @{
    duskrouter = $drCfg
    auto = @{ mode = 'enforce'; tiers = @{
      SIMPLE = @('conna/shared-m')
      MEDIUM = @('conna/shared-m', 'connb/shared-m')
      COMPLEX = @('conna/shared-m'); REASONING = @('conna/shared-m')
    } }
    routes = @{ explorer = @('conna/shared-m'); implementer = @('conna/shared-m') }
  } | ConvertTo-Json -Depth 8
  $cfg | Set-Content (Join-Path $dataDir 'config.json') -Encoding UTF8

  $env:DUSKROUTER_DATA_DIR = $dataDir
  $darkProc = Start-Process -FilePath $bin -ArgumentList 'serve', "--listen", "127.0.0.1:$darkPort" -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'dark-out.log') -RedirectStandardError (Join-Path $work 'dark-err.log')
  $darkReady = $false
  for ($i = 0; $i -lt 40; $i++) {
    try { $h = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$darkPort/healthz" -TimeoutSec 2; if ($h.StatusCode -eq 200) { $darkReady = $true; break } } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $darkReady) { throw "DuskRouter did not become ready on $darkPort; log: $(Get-Content (Join-Path $work 'dark-err.log') -Raw -ErrorAction SilentlyContinue)" }
  Write-Host "DuskRouter ready on $darkPort"

  $darkProc.Refresh()
  $rssIdle = $darkProc.WorkingSet64

  $token = (Get-Content (Join-Path $dataDir 'setup-token') -Raw).Trim()
  $boot = Invoke-WebRequest -UseBasicParsing -Method Post -Uri "http://127.0.0.1:$darkPort/api/auth/bootstrap" -ContentType 'application/json' -Body (@{ token = $token; password = 'bench-password-123' } | ConvertTo-Json) -TimeoutSec 20
  $master = ($boot.Content | ConvertFrom-Json).masterKey
  if (-not $master) { throw "bootstrap failed" }
  $putBody = $cfg
  $put = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$darkPort/api/config" -Headers @{ Authorization = "Bearer $master" } -ContentType 'application/json' -Body $putBody -TimeoutSec 20
  Write-Host "config PUT status: $($put.StatusCode)"

  $masterFile = Join-Path $work 'master.txt'
  $master | Set-Content -Encoding UTF8 $masterFile
  $env:CAP_MASTER_FILE = $masterFile
  $outJson = Join-Path $work 'capacity-results.json'

  $harnessOut = (& node $harness $darkPort $mockAPort $mockBPort ($payloadList -join ',') ($concList -join ',') $LbRequests $outJson 2>&1 | Out-String)
  Write-Host $harnessOut
  if ($LASTEXITCODE -ne 0) { throw "harness failed (exit $LASTEXITCODE)" }

  $darkProc.Refresh()
  $rssBusy = $darkProc.WorkingSet64

  $rawJson = Get-Content $outJson -Raw
  $R = $rawJson | ConvertFrom-Json
  if (-not $R.cells) { $R = $rawJson | ConvertFrom-Json }
  $global:CapR = $R

  $nowEastern = [System.TimeZoneInfo]::ConvertTimeFromUtc([DateTime]::UtcNow, [System.TimeZoneInfo]::FindSystemTimeZoneById('Eastern Standard Time'))
  $summary = [ordered]@{
    generatedUtc = (Get-Date).ToUniversalTime().ToString('o')
    generatedEastern = $nowEastern.ToString('yyyy-MM-dd HH:mm:ss') + ' America/New_York'
    host = $env:COMPUTERNAME; coresLogical = [Environment]::ProcessorCount
    rustc = $rustc; cargo = $cargo; node = $nodeV; docker = $dockerV
    binaryBytes = $binSize
    payloadsMiB = $payloadList; concurrencies = $concList; lbRequests = $LbRequests
    rssIdleMB = [Math]::Round($rssIdle / 1MB, 2); rssBusyMB = [Math]::Round($rssBusy / 1MB, 2)
    results = $R
  }
  $sidecar = Join-Path $Repo 'capacity-results.json'
  $summary | ConvertTo-Json -Depth 8 | Set-Content -Encoding UTF8 $sidecar
  Write-Host "`nWrote $sidecar"
  Write-Host "Workdir kept for logs: $work"

  # Console summary tables
  Write-Host "`n== Payload sweep (fixed c=$($concList[0])) =="
  foreach ($pdata in $summary.results.cells.PSObject.Properties) {
    $v = $pdata.Value
    if ($pdata.Name -like 'payload_*') {
      Write-Host ("{0,-22} via ok={1}/{2} ttftP50={3} ttftP99={4} overheadP50={5} directP50={6} statuses={7} mockA={8} mockB={9}" -f $pdata.Name, $v.via.ok, $v.via.n, $v.via.ttft.p50, $v.via.ttft.p99, $v.overhead.p50, $v.direct.ttft.p50, ($v.via.statuses | ConvertTo-Json -Compress), $v.mockA.chat, $v.mockB.chat)
    }
  }
  Write-Host "`n== Concurrency sweep (fixed $($payloadList[0]) MiB) =="
  foreach ($pdata in $summary.results.cells.PSObject.Properties) {
    $v = $pdata.Value
    if ($pdata.Name -like 'conc_*') {
      Write-Host ("{0,-22} via ok={1}/{2} ttftP50={3} ttftP99={4} overheadP50={5} directP50={6} statuses={7} wallMs={8} rps={9}" -f $pdata.Name, $v.via.ok, $v.via.n, $v.via.ttft.p50, $v.via.ttft.p99, $v.overhead.p50, $v.direct.ttft.p50, ($v.via.statuses | ConvertTo-Json -Compress), [Math]::Round($v.via.wallMs), [Math]::Round($v.via.rps, 1))
    }
  }
  Write-Host "`n== Load balancing =="
  $lb = $summary.results.lb
  Write-Host "distinct sessions headers: $($lb.distinctSessions.servedHeaderCounts | ConvertTo-Json -Compress) mockA=$($lb.distinctSessions.mockA.chat) mockB=$($lb.distinctSessions.mockB.chat) ok=$($lb.distinctSessions.ok)/$LbRequests"
  Write-Host "pinned session headers: $($lb.pinnedSession.servedHeaderCounts | ConvertTo-Json -Compress) mockA=$($lb.pinnedSession.mockA.chat) mockB=$($lb.pinnedSession.mockB.chat) ok=$($lb.pinnedSession.ok)/$LbRequests"
  Write-Host "`n== Held-body pressure =="
  foreach ($hcell in $summary.results.held.PSObject.Properties) {
    $hd = $hcell.Value
    Write-Host ("{0}: ok={1}/{2} statuses={3} wallMs={4} firstError={5}" -f $hcell.Name, $hd.ok, $hd.concurrency, ($hd.statuses | ConvertTo-Json -Compress), [Math]::Round($hd.wallMs), ($hd.firstError | ConvertTo-Json -Compress))
  }
  Write-Host "`n== Ceiling probes (413 boundary) =="
  foreach ($k in @('at31MiB','at32MiB','over33MiB')) {
    $pr = $summary.results.probes.$k
    Write-Host ("{0}: bytes={1} status={2} ok={3} durMs={4}" -f $k, $pr.bytes, $pr.status, $pr.ok, [Math]::Round($pr.durMs))
  }
  Write-Host "`nRSS idle=$([Math]::Round($rssIdle/1MB,2)) MB busy=$([Math]::Round($rssBusy/1MB,2)) MB"
}
finally {
  foreach ($p in @($darkProc, $mockProcA, $mockProcB)) {
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
  }
  if ($gateJob) { Stop-Job $gateJob -ErrorAction SilentlyContinue; Remove-Job $gateJob -Force -ErrorAction SilentlyContinue }
}
