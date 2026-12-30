<#
.SYNOPSIS
  DuskRouter benchmark gates (plan Task 31 / spec SS14.2).

.DESCRIPTION
  Builds/starts DuskRouter on a free loopback port with a temp data dir and a
  Node loopback mock upstream (+ mock JEV), then measures, where the current
  build supports it:
    (a) routing overhead (pure, judge-free) = via-DuskRouter TTFT - direct
        TTFT for judge-free legs only: the 100-turn tool loop (pin cache
        serves it, jevPosts=0, no judge HTTP) paired index-wise against
        the direct leg's first N samples, and a 32-concurrent Auto leg run
        with duskrouter.jevEnabled=false (no judge HTTP at all; PUT live,
        no restart needed). Sorted-sample p50/p99, never averages-only.
        Budget: p99 <10ms (2026-12-24 user decision; p50 no longer a gate).
        The earlier 32-stream Auto pinned leg (first-request, session
        shared across all streams) is kept only as a real-world
        first-request cost: its via-minus-direct (~209ms) is single-flight
        JEV coalescing - one judge call serialized across the batch -
        NOT routing overhead. It is labelled judgeCoalescing, not overhead.
    (b) concurrency run at the host logical-core count reporting p50/p95
    (c) SSE first-to-last-delta p99 (via vs direct)
    (d) JEV wrapper overhead excluding mock latency
    (e) 100-turn loop asserting 0 JEV posts on tool loops
    (f) RSS idle/busy (Process.WorkingSet64): host binary, plus the Docker
        image size and an optional container RSS cross-check when the
        duskrouter:latest image exists.

  KNOWN GAP (measured by this probe, 2026-12-23): the shipped binary's
  ProxyRuntime.upstream is never wired in production (lib.rs with_live_engine
  sets sessions/jev/adapter/store/catalog but no upstream; main.rs only calls
  with_data_dir). POST /v1/chat/completions therefore returns
  503 duskrouter_all_models_unavailable "no upstream client configured"
  before any upstream call. Only tests inject ReqwestUpstreamClient
  (with_upstream_dyn). This script detects that state live: it still
  measures the binary's own pre-upstream overhead (TTFT-via minus TTFT-like
  baseline capping), the direct mock baseline, SSE/JEV direct baselines,
  RSS, and it marks every via-proxy number that needs a wired upstream as
  <measured-pending: upstream not wired in binary> instead of inventing
  values. Re-run after B26/B27 (or whichever task wires with_upstream_dyn in
  lib.rs) land and the full table populates with no script changes.

  Extra measurements are only produced with real HTTP traffic; nothing is
  fabricated. Percentiles are nearest-rank over the sorted sample.

.PARAMETER SkipBuild
  Reuse target\release\duskrouter.exe if present (still required).

.PARAMETER Concurrency
  Number of concurrent streams for (a). Default 32 (spec SS14.2).

.PARAMETER Turns
  Tool-loop turns for (e). Default 100.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench.ps1
#>
[CmdletBinding()]
param(
  [switch]$SkipBuild,
  [int]$Concurrency = 32,
  [int]$Turns = 100
)

$ErrorActionPreference = 'Stop'
# Repo root is the parent of scripts\ regardless of caller CWD.
$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

function Free-Port {
  $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
  $l.Start(); $p = $l.LocalEndpoint.Port; $l.Stop(); $p
}

function Get-Percentile([double[]]$Sorted, [double]$Pct) {
  if ($Sorted.Count -eq 0) { return $null }
  $rank = [Math]::Ceiling($Pct / 100.0 * $Sorted.Count)
  $idx = [Math]::Max(0, [Math]::Min($Sorted.Count - 1, [int]$rank - 1))
  $Sorted[$idx]
}

function Format-Ms($v) {
  if ($null -eq $v) { '<pending>' } else { '{0:N2}' -f [double]$v }
}

function Verdict($value, $budget, $unit) {
  if ($null -eq $value) { return 'PENDING' }
  if ([double]$value -le [double]$budget) { "PASS (<=$budget $unit)" } else { "MISS (>$budget $unit)" }
}

Write-Host "== DuskRouter bench (Task 31) =="
Write-Host "repo: $Repo"
Write-Host "cores (logical): $([Environment]::ProcessorCount)  host: $env:COMPUTERNAME"

# ---- toolchain / env facts (also written into the JSON sidecar) ----
$rustc = (& rustc --version 2>&1 | Out-String).Trim()
$cargo = (& cargo --version 2>&1 | Out-String).Trim()
$nodeV = (& node --version 2>&1 | Out-String).Trim()
$dockerV = (& docker --version 2>&1 | Out-String).Trim()
Write-Host "rustc: $rustc"
Write-Host "cargo: $cargo"
Write-Host "node:  $nodeV"
Write-Host "docker: $dockerV"

# ---- build release binary if needed ----
$bin = Join-Path $Repo 'target\release\duskrouter.exe'
if (-not $SkipBuild -or -not (Test-Path $bin)) {
  Write-Host "`ncargo build --release -p duskrouter-server ..."
  Push-Location $Repo
  try {
    # PS 5.1 turns native stderr into NativeCommandError under
    # $ErrorActionPreference='Stop'; drop to Continue for cargo (whose
    # warnings go to stderr) and capture; $LASTEXITCODE still gates.
    $buildLog = Join-Path ([System.IO.Path]::GetTempPath()) ("duskrouter-bench-build-" + [Guid]::NewGuid().ToString('N').Substring(0, 8) + ".log")
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & cargo build --release -p duskrouter-server *> $buildLog } finally { $ErrorActionPreference = $prevEap }
    $buildOut = (Get-Content $buildLog -Raw -ErrorAction SilentlyContinue)
    if ($LASTEXITCODE -ne 0) {
      Write-Host $buildOut
      throw "cargo build failed (exit $LASTEXITCODE) - see docs/benchmark-report.md pending notes"
    }
    Write-Host "build ok"
  } finally { Pop-Location }
}
if (-not (Test-Path $bin)) { throw "release binary missing: $bin" }
$binSize = (Get-Item $bin).Length
Write-Host "binary: $bin ($binSize bytes)"

# ---- temp workspace + mock upstream (Node, loopback) ----
# ponytail: flag-file gate job env var name BENCH_FLAG_OFF set after config PUT (see harness run); see Set-JevEnabled note.
$work = Join-Path $env:TEMP ("duskrouter-bench-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
$dataDir = Join-Path $work 'data'
New-Item -ItemType Directory -Force $dataDir | Out-Null
$mockPort = Free-Port
$darkPort = Free-Port
$mockScript = Join-Path $work 'mock-upstream.mjs'
@'
import http from 'node:http';
const port = Number(process.env.MOCK_PORT || 0);
const counts = { chat: 0, models: 0, jev: 0, other: 0 };
function sendJson(res, status, obj) {
  const text = JSON.stringify(obj);
  res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) });
  res.end(text);
}
function sseChunk(model, delta, finish) {
  return `data: ${JSON.stringify({ id: 'chatcmpl-bench', object: 'chat.completion.chunk', created: 1, model, choices: [{ index: 0, delta, finish_reason: finish ?? null }] })}\n\n`;
}
const server = http.createServer((req, res) => {
  // PERF-HARNESS: a streaming upstream must not Nagle its small SSE
  // writes (measured ~15.6 ms Windows-tick stall per turn once the
  // pooled connection is warm — peer Nagle on the mock, not router
  // work). Matches production SSE endpoints' flush-per-chunk shape.
  req.socket.setNoDelay(true);
  const url = new URL(req.url, 'http://127.0.0.1');
  let body = '';
  req.on('data', (c) => { body += c; });
  req.on('end', () => {
    let parsed = null;
    try { parsed = body ? JSON.parse(body) : null; } catch { parsed = null; }
    if (url.pathname === '/__stats') { sendJson(res, 200, counts); return; }
    if (url.pathname === '/__reset') { counts.chat = 0; counts.models = 0; counts.jev = 0; counts.other = 0; sendJson(res, 200, { ok: true }); return; }
    if (url.pathname === '/jev' && req.method === 'POST') {
      counts.jev += 1;
      sendJson(res, 200, { answers: { tier: { choice: 'MEDIUM', probabilities: { SIMPLE: 0.1, MEDIUM: 0.8, COMPLEX: 0.05, REASONING: 0.05 } }, struggle: { noul: 0.1 } } });
      return;
    }
    if (url.pathname === '/v1/models' && req.method === 'GET') {
      counts.models += 1;
      sendJson(res, 200, { object: 'list', data: [{ id: 'simple-m', object: 'model', created: 1, owned_by: 'bench' }] });
      return;
    }
    if (url.pathname === '/v1/chat/completions' && req.method === 'POST') {
      counts.chat += 1;
      const model = (parsed && typeof parsed.model === 'string' && parsed.model) || 'simple-m';
      const bare = model.includes('/') ? model.split('/').pop() : model;
      if (parsed && parsed.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
        for (const p of [
          sseChunk(bare, { role: 'assistant' }),
          sseChunk(bare, { content: 'hello ' }),
          sseChunk(bare, { content: 'world' }),
          `data: ${JSON.stringify({ id: 'chatcmpl-bench', object: 'chat.completion.chunk', created: 1, model: bare, choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } })}\n\n`,
          'data: [DONE]\n\n',
        ]) res.write(p);
        res.end();
        return;
      }
      sendJson(res, 200, { id: 'chatcmpl-bench', object: 'chat.completion', created: 1, model: bare, choices: [{ index: 0, message: { role: 'assistant', content: 'hello world' }, finish_reason: 'stop' }], usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 } });
      return;
    }
    counts.other += 1;
    sendJson(res, 404, { error: { message: 'mock: not found', type: 'invalid_request_error' } });
  });
});
server.listen(port, '127.0.0.1', () => console.log(`mock listening on ${server.address().port}`));
'@ | Set-Content -Encoding UTF8 $mockScript

$harness = Join-Path $work 'harness.mjs'
@'
import fs from 'node:fs';
const [darkPort, mockPort, concurrencyRaw, turnsRaw, outPath] = process.argv.slice(2);
const concurrency = Number(concurrencyRaw || 32);
const turns = Number(turnsRaw || 100);
const base = `http://127.0.0.1:${darkPort}`;
const mock = `http://127.0.0.1:${mockPort}`;
const master = fs.readFileSync(process.env.BENCH_MASTER_FILE, 'utf8').trim();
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

async function mockStats() {
  const r = await fetch(`${mock}/__stats`);
  return r.json();
}
async function mockReset() { await fetch(`${mock}/__reset`); }

// One streamed request; returns TTFT (request -> first data payload with
// content), SSE span (first content delta -> last content delta), status.
async function streamOnce(url, body, headers) {
  const t0 = performance.now();
  const resp = await fetch(url, { method: 'POST', headers, body: JSON.stringify(body) });
  if (!resp.ok) {
    const text = await resp.text().catch(() => '');
    return { ok: false, status: resp.status, ttft: performance.now() - t0, span: null, head: text.slice(0, 200) };
  }
  const reader = resp.body.getReader();
  const decoder = new TextDecoder();
  let buf = '';
  let ttft = null;
  let firstDelta = null;
  let lastDelta = null;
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
      let deltaText = '';
      try {
        const j = JSON.parse(payload);
        const d = j?.choices?.[0]?.delta;
        deltaText = (d && typeof d.content === 'string') ? d.content : '';
      } catch { /* ignore non-JSON frames */ }
      const now = performance.now();
      if (ttft === null) ttft = now - t0;
      if (deltaText) {
        if (firstDelta === null) firstDelta = now;
        lastDelta = now;
      }
    }
  }
  return { ok: true, status: resp.status, ttft: ttft ?? (performance.now() - t0), span: (firstDelta !== null && lastDelta !== null) ? (lastDelta - firstDelta) : null };
}

// B39 (harness-only): spec SS7.2 accepts Auto / router slug / role only —
// a pinned conn/model ref 400s duskrouter_no_capacity before upstream.
// "Pinned" here = an Auto session already pinned to a tier (same session
// id across the 32 streams), i.e. the pin path the latency budget names.
// Direct leg keeps the mock model id (straight to mock, no router).
const pinBody = { model: 'Auto', stream: true, messages: [{ role: 'user', content: 'hi' }] };
const directBody = { model: 'testconn/simple-m', stream: true, messages: [{ role: 'user', content: 'hi' }] };
const toolBody = {
  model: 'Auto', stream: true,
  messages: [
    { role: 'system', content: 'sys' },
    { role: 'user', content: 'run it' },
    { role: 'assistant', content: null, tool_calls: [{ id: 'c1', type: 'function', function: { name: 'shell', arguments: '{"command":"x"}' } }] },
    { role: 'tool', tool_call_id: 'c1', name: 'shell', content: 'ok output' },
  ],
  tools: [{ type: 'function', function: { name: 'shell', parameters: {} } }],
};
// B35/B39: a short no-tools ask lands in the Title bucket (0 JEV calls).
// The JEV wrapper leg is a PRIMARY ask: carry a tools array so purpose
// Primary holds and the judge actually runs.
const primaryBody = { model: 'Auto', stream: true, messages: [{ role: 'user', content: 'explain this please' }], tools: [{ type: 'function', function: { name: 'shell', parameters: {} } }] };

// ---- (a) direct baseline: 32 concurrent streams straight to the mock ----
await mockReset();
const directResults = await Promise.all(Array.from({ length: concurrency }, () =>
  streamOnce(`${mock}/v1/chat/completions`, directBody, { 'content-type': 'application/json' })));
const directTtft = directResults.filter((r) => r.ok).map((r) => r.ttft);
const directSpan = directResults.filter((r) => r.ok && r.span !== null).map((r) => r.span);
const directStatsAfter = await mockStats();

// ---- (a/b/c/d/e) via DuskRouter ----
await mockReset();
const viaHeaders = { ...H, 'x-opencode-session-id': 'ses_bench_pin' };
const viaResults = await Promise.all(Array.from({ length: concurrency }, () =>
  streamOnce(`${base}/v1/chat/completions`, pinBody, viaHeaders)));
const viaOk = viaResults.filter((r) => r.ok);
const viaTtft = viaOk.map((r) => r.ttft);
const viaSpan = viaOk.filter((r) => r.span !== null).map((r) => r.span);
const viaStatus = viaResults.length ? viaResults[0].status : null;
const viaHead = viaResults.length && !viaResults[0].ok ? viaResults[0].head : null;
const viaStatsAfter = await mockStats();
const upstreamWired = viaOk.length > 0;

// Paired overhead only when both sides measured the same streams.
// NOTE: this is the first-request leg with one shared session id, so
// its via-minus-direct is single-flight JEV coalescing (one judge call
// serialized across the batch), NOT pure routing overhead. Pure
// routing overhead is toolOverhead / routingLeg.overhead below.
let overhead = null;
if (viaTtft.length === directTtft.length && viaTtft.length > 0) {
  const pairs = viaTtft.map((v, i) => v - directTtft[i]);
  overhead = summarize(pairs);
}
const judgeCoalescing = overhead;

// ---- (c) SSE span via vs direct (same pairing rule) ----
let sseVia = null, sseDirect = null;
if (viaSpan.length > 0) sseVia = summarize(viaSpan);
if (directSpan.length > 0) sseDirect = summarize(directSpan);

// ---- (d) JEV wrapper: primary ask (needs JEV) TTFT minus pinned TTFT,
// mock JEV latency excluded by construction check below (mock jev count).
await mockReset();
const jevBefore = (await mockStats()).jev;
const primary = await streamOnce(`${base}/v1/chat/completions`, primaryBody, { ...H, 'x-opencode-session-id': 'ses_bench_jev' });
const jevAfterStats = await mockStats();
const jevPosts = jevAfterStats.jev - jevBefore;
let jevWrapper = null;
if (primary.ok && viaTtft.length > 0) {
  jevWrapper = { primaryTtftMs: primary.ttft, pinnedTtftP50: pct(viaTtft, 50), wrapperMs: primary.ttft - pct(viaTtft, 50), jevPosts };
}

// ---- (e) 100-turn tool loop: assert 0 JEV posts ----
await mockReset();
let toolOk = 0, toolFail = 0;
let firstToolError = null;
const toolTtft = [];
for (let i = 0; i < turns; i++) {
  const r = await streamOnce(`${base}/v1/chat/completions`, toolBody, { ...H, 'x-opencode-session-id': 'ses_bench_tool' });
  if (r.ok) { toolOk += 1; toolTtft.push(r.ttft); }
  else { toolFail += 1; if (!firstToolError) firstToolError = { status: r.status, head: r.head }; }
}
const toolStats = await mockStats();

// ---- (a2) pure routing overhead, judge-free: tool-loop leg minus a
// sequential direct baseline (same shape, no DuskRouter in path). The
// tool leg is served from the pin cache (jevPosts=0 asserted), so no
// judge HTTP time sits inside its TTFT: via-minus-direct here is
// DuskRouter's own resolve/weight/adapter/SSE/settle time. The direct
// leg above is 32-way concurrent, so it cannot pair with this
// sequential leg (that subtraction would be concurrency artifact);
// a sequential direct baseline of `turns` samples gives like-for-like
// pairs.
let directSeqTtft = [];
await mockReset();
for (let i = 0; i < turns; i++) {
  const r = await streamOnce(`${mock}/v1/chat/completions`, directBody, { 'content-type': 'application/json' });
  if (r.ok) directSeqTtft.push(r.ttft);
}
let toolOverhead = null;
if (toolTtft.length > 0 && toolTtft.length === directSeqTtft.length) {
  toolOverhead = summarize(toolTtft.map((v, i) => v - directSeqTtft[i]));
}
const toolTtftSummary = summarize(toolTtft);
const directSeqSummary = summarize(directSeqTtft);

// ---- (a3) pure routing overhead, judge-disabled: 32 concurrent Auto
// streams with jevEnabled=false (the PS host PUTs that config between
// harness phases via /__jev_off /__jev_on control paths below, which
// the host intercepts). No judge HTTP is possible in this leg at all,
// so via-minus-direct is routing overhead under real concurrency.
let routingLeg = null;
try {
  // Signal the PS host gate job to PUT jevEnabled=false (live, no
  // restart), then wait briefly for the config swap to land.
  const flagOff = process.env.BENCH_FLAG_OFF;
  if (flagOff) { fs.writeFileSync(flagOff, 'off'); }
  await new Promise((r) => setTimeout(r, 750));
  await mockReset();
  // Distinct session id per stream: a SHARED session id serializes on the
  // per-session lock (and single-flight judge when enabled), which is
  // coalescing, not routing. Distinct sessions = one user each, the
  // real concurrent shape; judge HTTP is off either way.
  const jevOffResults = await Promise.all(Array.from({ length: concurrency }, (_unused, i) =>
    streamOnce(`${base}/v1/chat/completions`, pinBody, { ...H, 'x-opencode-session-id': `ses_bench_nojev_${i}` })));
  const jevOffOk = jevOffResults.filter((r) => r.ok);
  const jevOffTtft = jevOffOk.map((r) => r.ttft);
  const jevOffStats = await mockStats();
  let jevOffOverhead = null;
  if (jevOffTtft.length === directTtft.length && jevOffTtft.length > 0) {
    jevOffOverhead = summarize(jevOffTtft.map((v, i) => v - directTtft[i]));
  }
  routingLeg = {
    jevEnabled: false,
    n: jevOffOk.length,
    ttft: summarize(jevOffTtft),
    overhead: jevOffOverhead,
    jevPosts: jevOffStats.jev,
    chatPosts: jevOffStats.chat,
    firstError: jevOffResults.length && !jevOffResults[0].ok ? { status: jevOffResults[0].status, head: jevOffResults[0].head } : null,
  };
} finally {
  const flagOff = process.env.BENCH_FLAG_OFF;
  if (flagOff) { try { fs.unlinkSync(flagOff); } catch {} }
  await new Promise((r) => setTimeout(r, 300));
}

fs.writeFileSync(outPath, JSON.stringify({
  concurrency,
  directTtft: summarize(directTtft),
  directSse: sseDirect,
  directStats: directStatsAfter,
  viaStatus,
  viaHead,
  viaTtft: summarize(viaTtft),
  viaSse: sseVia,
  overhead,
  judgeCoalescing,
  toolOverhead,
  toolTtft: toolTtftSummary,
  directSeqTtft: directSeqSummary,
  routingLeg,
  upstreamWired,
  viaStats: viaStatsAfter,
  jevWrapper,
  jevPosts,
  toolLoop: { turns, ok: toolOk, fail: toolFail, jevPosts: toolStats.jev, chatPosts: toolStats.chat, firstError: firstToolError },
}, null, 2));
console.log('harness done', JSON.stringify({ upstreamWired, viaStatus, directN: directTtft.length, viaN: viaTtft.length }));
'@ | Set-Content -Encoding UTF8 $harness

$mockProc = $null; $darkProc = $null
try {
  $env:MOCK_PORT = "$mockPort"
  $mockProc = Start-Process -FilePath node -ArgumentList "`"$mockScript`"" -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'mock-out.log') -RedirectStandardError (Join-Path $work 'mock-err.log')
  $mockReady = $false
  for ($i = 0; $i -lt 40; $i++) {
    try { $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$mockPort/__stats" -TimeoutSec 2; $mockReady = $true; break } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $mockReady) { throw "mock upstream did not become ready on $mockPort" }
  Write-Host "mock upstream ready on 127.0.0.1:$mockPort (pid $($mockProc.Id))"

  # Pre-write config.json (loaded on first GUI/api touch; PUT below is authoritative).
  $cfg = @{
    version = 1
    duskrouter = @{
      connections = @{ testconn = @{ type = 'openai-compat'; baseUrl = "http://127.0.0.1:$mockPort" } }
      maxFailoverAttempts = 4; firstChunkTimeoutMs = 60000
      jevUrl = "http://127.0.0.1:$mockPort/jev"; jevEnabled = $true; jevModel = 'bench-mock'
      jevTimeoutMs = 2000; jevMaxInFlight = 1
      auxiliaryModel = 'testconn/simple-m'; compactionModel = 'testconn/simple-m'
    }
    auto = @{ mode = 'enforce'; tiers = @{ SIMPLE = @('testconn/simple-m'); MEDIUM = @('testconn/med-m'); COMPLEX = @('testconn/complex-m'); REASONING = @('testconn/reason-m') } }
    routes = @{ explorer = @('testconn/med-m'); implementer = @('testconn/med-m') }
  } | ConvertTo-Json -Depth 8
  $cfg | Set-Content (Join-Path $dataDir 'config.json') -Encoding UTF8

  $env:DUSKROUTER_DATA_DIR = $dataDir
  $darkProc = Start-Process -FilePath $bin -ArgumentList 'serve', "--listen", "127.0.0.1:$darkPort" -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'dark-out.log') -RedirectStandardError (Join-Path $work 'dark-err.log')
  $darkReady = $false
  for ($i = 0; $i -lt 40; $i++) {
    try { $h = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$darkPort/healthz" -TimeoutSec 2; if ($h.StatusCode -eq 200) { $darkReady = $true; break } } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $darkReady) { throw "DuskRouter did not become ready on $darkPort; log: $(Get-Content (Join-Path $work 'dark-err.log') -Raw -ErrorAction SilentlyContinue)" }
  Write-Host "DuskRouter ready on 127.0.0.1:$darkPort (pid $($darkProc.Id))"

  # RSS idle (host process, before traffic).
  $darkProc.Refresh()
  $rssIdle = $darkProc.WorkingSet64

  # Bootstrap admin (one-time token from data dir -> master key, shown once).
  $token = (Get-Content (Join-Path $dataDir 'setup-token') -Raw).Trim()
  $boot = Invoke-WebRequest -UseBasicParsing -Method Post -Uri "http://127.0.0.1:$darkPort/api/auth/bootstrap" -ContentType 'application/json' -Body (@{ token = $token; username = 'bench-admin'; password = 'bench-password-123' } | ConvertTo-Json) -TimeoutSec 20
  $master = ($boot.Content | ConvertFrom-Json).masterKey
  if (-not $master) { throw "bootstrap returned no masterKey" }
  # PUT bench config through the API so the in-memory ArcSwap snapshot carries it.
  $putBody = @{
    duskrouter = @{
      connections = @{ testconn = @{ type = 'openai-compat'; baseUrl = "http://127.0.0.1:$mockPort" } }
      maxFailoverAttempts = 4; firstChunkTimeoutMs = 60000
      jevUrl = "http://127.0.0.1:$mockPort/jev"; jevEnabled = $true; jevModel = 'bench-mock'
      jevTimeoutMs = 2000; jevMaxInFlight = 1
      auxiliaryModel = 'testconn/simple-m'; compactionModel = 'testconn/simple-m'
    }
    auto = @{ mode = 'enforce'; tiers = @{ SIMPLE = @('testconn/simple-m'); MEDIUM = @('testconn/med-m'); COMPLEX = @('testconn/complex-m'); REASONING = @('testconn/reason-m') } }
    routes = @{ explorer = @('testconn/med-m'); implementer = @('testconn/med-m') }
  } | ConvertTo-Json -Depth 8
  $put = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$darkPort/api/config" -Headers @{ Authorization = "Bearer $master" } -ContentType 'application/json' -Body $putBody -TimeoutSec 20
  Write-Host "config PUT status: $($put.StatusCode)"

  # Run the Node measurement harness (streams, TTFT/span timing, JEV/tool assertions).
  $masterFile = Join-Path $work 'master.txt'
  $master | Set-Content -Encoding UTF8 $masterFile
  $env:BENCH_MASTER_FILE = $masterFile
  $outJson = Join-Path $work 'results.json'
  # Judge-disabled routing leg: the harness fires POST /__jev_off on the
  # mock when it reaches that leg (and /__jev_on to restore). That call
  # lands on the MOCK, not on us, so this host instead polls the mock's
  # /__stats?? No: the mock is a dumb counter server. We run the harness
  # with a control-file gate: the harness writes <work>\jev-off.flag /
  # removes it, and a background job here watches for the flag and PUTs
  # jevEnabled=false (then true on removal). Config PUT is live (no
  # restart needed - B39 set_config_value rebuilds the JEV client).
  $flagOff = Join-Path $work 'jev-off.flag'
  function Set-JevEnabled([bool]$Enabled) {
    $body = @{ duskrouter = @{ jevEnabled = $Enabled } } | ConvertTo-Json -Depth 6
    $null = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$darkPort/api/config" -Headers @{ Authorization = "Bearer $master" } -ContentType 'application/json' -Body $body -TimeoutSec 20
  }
  $gateJob = Start-Job -ScriptBlock {
    param($FlagOff, $DarkPort, $Master)
    function Set-J($en) {
      $b = @{ duskrouter = @{ jevEnabled = $en } } | ConvertTo-Json -Depth 6
      $null = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$DarkPort/api/config" -Headers @{ Authorization = "Bearer $Master" } -ContentType 'application/json' -Body $b -TimeoutSec 20
    }
    $off = $false
    while ($true) {
      $present = Test-Path $FlagOff
      if ($present -and -not $off) { Set-J $false; $off = $true }
      elseif (-not $present -and $off) { Set-J $true; $off = $false }
      Start-Sleep -Milliseconds 50
    }
  } -ArgumentList $flagOff, $darkPort, $master
  $env:BENCH_FLAG_OFF = $flagOff
  $harnessOut = (& node $harness $darkPort $mockPort $Concurrency $Turns $outJson 2>&1 | Out-String)
  Stop-Job $gateJob -ErrorAction SilentlyContinue
  Remove-Job $gateJob -Force -ErrorAction SilentlyContinue
  # Ensure judge is back on for any later phase (idempotent live PUT).
  try { Set-JevEnabled $true } catch { Write-Host "WARN restore jevEnabled=true failed: $_" }
  Write-Host $harnessOut
  if ($LASTEXITCODE -ne 0) { throw "harness failed (exit $LASTEXITCODE)" }
  # NOTE: ConvertFrom-Json here returned the raw string in PS 5.1 when piped
  # from Get-Content -Raw in this host (properties empty); parse via variable.
  $rawJson = Get-Content $outJson -Raw
  $R = $rawJson | ConvertFrom-Json
  if (-not $R.directTtft) { $R = ConvertFrom-Json $rawJson }
  Write-Host "harness parsed: directN=$($R.directTtft.n) viaN=$($R.viaTtft.n) toolJev=$($R.toolLoop.jevPosts)"
  $global:BenchR = $R

  # RSS busy (host process, under the 32-stream load just applied).
  $darkProc.Refresh()
  $rssBusy = $darkProc.WorkingSet64

  # Docker cross-check: image size always; container RSS only if image exists.
  # The host DuskRouter still holds $darkPort here, so the container publishes
  # on a FRESH free port (never the host bench port).
  $imageSize = $null; $containerRss = $null; $containerNote = 'duskrouter:latest image not found; host-process RSS only (say-so path)'
  $img = (& docker images duskrouter:latest --format '{{.Size}}' 2>&1 | Out-String).Trim()
  if ($img -and $img -notmatch 'error') {
    $imageSize = $img
    $cname = 'duskrouter-bench'
    $null = (& docker rm -f $cname 2>&1 | Out-String)
    $vol = "duskrouter-bench-vol-$([Guid]::NewGuid().ToString('N').Substring(0,8))"
    $contPort = Free-Port
    # Container path inside the image; data on a throwaway volume; loopback-only publish.
    $runOut = (& docker run -d --name $cname -p "127.0.0.1:${contPort}:4141" -v "${vol}:/data" -e "TZ=America/New_York" duskrouter:latest 2>&1 | Out-String)
    $contReady = $false
    for ($i = 0; $i -lt 40; $i++) {
      try { $h = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$contPort/healthz" -TimeoutSec 2; if ($h.StatusCode -eq 200) { $contReady = $true; break } } catch { Start-Sleep -Milliseconds 500 }
    }
    if ($contReady) {
      $stats = (& docker stats --no-stream --format '{{.MemUsage}}' $cname 2>&1 | Out-String).Trim()
      $containerRss = $stats
      $containerNote = "container RSS (docker stats): $stats"
    } else {
      $containerNote = "container did not become ready on $contPort; docker run output: $($runOut.Trim())"
    }
    $null = (& docker rm -f $cname 2>&1 | Out-String)
    $null = (& docker volume rm $vol 2>&1 | Out-String)
  }

  # ---- verdict table (spec SS14.2 budgets) ----
  $cores = [Environment]::ProcessorCount
  $ohP50 = if ($R.overhead) { $R.overhead.p50 } else { $null }
  $ohP99 = if ($R.overhead) { $R.overhead.p99 } else { $null }
  $jcP50 = if ($R.judgeCoalescing) { $R.judgeCoalescing.p50 } else { $null }
  $jcP99 = if ($R.judgeCoalescing) { $R.judgeCoalescing.p99 } else { $null }
  $rtP50 = if ($R.toolOverhead) { $R.toolOverhead.p50 } else { $null }
  $rtP99 = if ($R.toolOverhead) { $R.toolOverhead.p99 } else { $null }
  $rlP50 = if ($R.routingLeg -and $R.routingLeg.overhead) { $R.routingLeg.overhead.p50 } else { $null }
  $rlP99 = if ($R.routingLeg -and $R.routingLeg.overhead) { $R.routingLeg.overhead.p99 } else { $null }
  $sseP99 = if ($R.viaSse) { $R.viaSse.p99 } else { $null }
  $jevW = if ($R.jevWrapper) { $R.jevWrapper.wrapperMs } else { $null }
  $toolJev = if ($R.toolLoop) { $R.toolLoop.jevPosts } else { $null }

  Write-Host "`n=== SS14.2 budget table ==="
  Write-Host ("{0,-58} {1,16} {2,16}  {3}" -f 'Metric', 'Measured', 'Budget', 'Verdict')
  $rows = @(
    @("Routing overhead p50 (tool-loop, judge-free, vs sequential direct)", (Format-Ms $rtP50), '(info)', 'info'),
    @("Routing overhead p99 (tool-loop, judge-free, vs sequential direct)", (Format-Ms $rtP99), '10 ms', (Verdict $rtP99 9.999 'ms')),
    @("Routing overhead p50 (Auto 32 concurrent, jevEnabled=false)", (Format-Ms $rlP50), '(info)', 'info'),
    @("Routing overhead p99 (Auto 32 concurrent, jevEnabled=false)", (Format-Ms $rlP99), '10 ms', (Verdict $rlP99 9.999 'ms')),
    @("First-request judge coalescing p50 (32 Auto, shared session; not routing)", (Format-Ms $jcP50), '(info)', '= judge HTTP'),
    @("First-request judge coalescing p99 (32 Auto, shared session; not routing)", (Format-Ms $jcP99), '(info)', '= judge HTTP'),
    @("SSE first-to-last-delta p99 (via, 32 streams)", (Format-Ms $sseP99), '3 ms', (Verdict $sseP99 3 'ms')),
    @("JEV wrapper overhead excl. mock latency", (Format-Ms $jevW), '5 ms', (Verdict $jevW 5 'ms')),
    @("Tool-loop JEV posts over $Turns turns (budget 0)", $(if ($null -ne $toolJev) { "$toolJev posts" } else { '<pending>' }), '0 posts', $(if ($null -ne $toolJev -and $toolJev -eq 0) { 'PASS' } elseif ($null -ne $toolJev) { 'MISS' } else { 'PENDING' })),
    @("RSS idle (host process)", ('{0:N1} MB' -f ($rssIdle / 1MB)), '30 MB', (Verdict ($rssIdle / 1MB) 30 'MB')),
    @("RSS busy (host process, 32 streams)", ('{0:N1} MB' -f ($rssBusy / 1MB)), '80 MB', (Verdict ($rssBusy / 1MB) 80 'MB'))
  )
  foreach ($row in $rows) { Write-Host ("{0,-58} {1,16} {2,16}  {3}" -f $row[0], $row[1], $row[2], $row[3]) }
  Write-Host "`nConcurrency run (direct baseline, n=$($R.directTtft.n), cores=$cores): p50=$(Format-Ms $R.directTtft.p50) ms p95=$(Format-Ms $R.directTtft.p95) ms p99=$(Format-Ms $R.directTtft.p99) ms"
  if ($R.viaTtft.n -gt 0) { Write-Host "Concurrency run (via DuskRouter, n=$($R.viaTtft.n)): p50=$(Format-Ms $R.viaTtft.p50) ms p95=$(Format-Ms $R.viaTtft.p95) ms p99=$(Format-Ms $R.viaTtft.p99) ms" }
  else { Write-Host "Concurrency run (via DuskRouter): <measured-pending: upstream not wired in binary> (via status $($R.viaStatus): $($R.viaHead))" }
  if ($R.directSse) { Write-Host "Direct SSE span p99: $(Format-Ms $R.directSse.p99) ms (n=$($R.directSse.n))" } else { Write-Host "Direct SSE span: <pending> (no direct samples)" }
  Write-Host "Docker image duskrouter:latest size: $(if ($imageSize) { $imageSize } else { '<not built>' })"
  Write-Host "Container RSS: $containerNote"
  Write-Host "Tool loop: ok=$($R.toolLoop.ok) fail=$($R.toolLoop.fail) jevPosts=$($R.toolLoop.jevPosts) chatPosts=$($R.toolLoop.chatPosts) firstError=$($R.toolLoop.firstError | ConvertTo-Json -Compress)"
  if ($R.toolTtft) { Write-Host "Tool-loop TTFT (via, judge-free): p50=$(Format-Ms $R.toolTtft.p50) ms p95=$(Format-Ms $R.toolTtft.p95) ms p99=$(Format-Ms $R.toolTtft.p99) ms n=$($R.toolTtft.n)" }
  if ($R.directSeqTtft) { Write-Host "Direct sequential TTFT baseline: p50=$(Format-Ms $R.directSeqTtft.p50) ms p95=$(Format-Ms $R.directSeqTtft.p95) ms p99=$(Format-Ms $R.directSeqTtft.p99) ms n=$($R.directSeqTtft.n)" }
  if ($R.routingLeg) { Write-Host "Judge-disabled leg (Auto $Concurrency concurrent, jevEnabled=false): ok=$($R.routingLeg.n) jevPosts=$($R.routingLeg.jevPosts) chatPosts=$($R.routingLeg.chatPosts) ttftP50=$(Format-Ms $R.routingLeg.ttft.p50) ms overheadP50=$(Format-Ms $R.routingLeg.overhead.p50) ms" }
  if ($R.judgeCoalescing) { Write-Host "First-request judge coalescing (shared session, 32 concurrent): p50=$(Format-Ms $R.judgeCoalescing.p50) ms p99=$(Format-Ms $R.judgeCoalescing.p99) ms -- judge HTTP time, not routing overhead" }

  # JSON sidecar next to the script's callers can parse (bench-results.json in workdir copy).
  $sidecar = Join-Path $Repo 'bench-results.json'
  $nowEastern = [System.TimeZoneInfo]::ConvertTimeFromUtc([DateTime]::UtcNow, [System.TimeZoneInfo]::FindSystemTimeZoneById('Eastern Standard Time'))
  $summary = [ordered]@{
    generatedUtc = (Get-Date).ToUniversalTime().ToString('o')
    generatedEastern = $nowEastern.ToString('yyyy-MM-dd HH:mm:ss') + ' America/New_York'
    host = $env:COMPUTERNAME; coresLogical = $cores
    rustc = $rustc; cargo = $cargo; node = $nodeV; docker = $dockerV
    binaryBytes = $binSize; concurrency = $Concurrency; turns = $Turns
    rssIdleMB = [Math]::Round($rssIdle / 1MB, 2); rssBusyMB = [Math]::Round($rssBusy / 1MB, 2)
    imageSize = $imageSize; containerRss = $containerRss; containerNote = $containerNote
    directTtft = $BenchR.directTtft; directSse = $BenchR.directSse; directMockStats = $BenchR.directStats
    viaStatus = $BenchR.viaStatus; viaHead = $BenchR.viaHead; viaTtft = $BenchR.viaTtft; viaSse = $BenchR.viaSse
    overhead = $BenchR.overhead; judgeCoalescing = $BenchR.judgeCoalescing
    routingOverheadToolLoop = $BenchR.toolOverhead; toolTtft = $BenchR.toolTtft; directSequentialTtft = $BenchR.directSeqTtft
    routingLegJevDisabled = $BenchR.routingLeg
    upstreamWired = $BenchR.upstreamWired; viaMockStats = $BenchR.viaStats
    jevWrapper = $BenchR.jevWrapper; jevPosts = $BenchR.jevPosts; toolLoop = $BenchR.toolLoop
    budgets = [ordered]@{ routingP50Ms = $null; routingP99Ms = 10; pinnedP50Ms = $null; pinnedP99Ms = 10; sseP99Ms = 3; jevWrapperMs = 5; rssIdleMB = 30; rssBusyMB = 80 }
  }
  $summary | ConvertTo-Json -Depth 6 | Set-Content -Encoding UTF8 $sidecar
  Write-Host "`nWrote $sidecar"
  Write-Host "Workdir kept for logs: $work"
}
finally {
  foreach ($p in @($darkProc, $mockProc)) {
    if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
  }
}
