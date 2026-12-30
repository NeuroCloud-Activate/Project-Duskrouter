<#
.SYNOPSIS
DuskRouter Linux-container routing-overhead bench (throwaway container).

.DESCRIPTION
Reuses scripts/bench.ps1's measurement method verbatim (Node mock upstream on
the host, same harness legs, same percentile method) but runs DuskRouter in a
THROWAWAY container from a given image tag instead of the native Windows
binary. Legs, all from the same host-side Node client:
  (a) direct baseline: 32 concurrent streams straight to the mock.
  (b) via container: 32 concurrent Auto streams, shared session (first-request
      judge coalescing; labelled, not routing overhead).
  (c) JEV wrapper: one primary ask with tools (mock judge latency ~0).
  (d) tool loop: 100 sequential turns through the container; mock JEV counter
      must stay 0 (pin-cache path = judge-free). Paired against a sequential
      direct baseline run in the same harness -> pure routing overhead.
  (e) judge-disabled leg: 32 concurrent Auto streams, distinct session per
      stream, jevEnabled=false PUT live before the leg (no judge HTTP at all);
      via-minus-direct is routing overhead under real concurrency.
  (f) container memory via `docker stats --no-stream` (idle and busy).
Budget: routing overhead p99 < 10 ms (2026-12-24 user decision).
Container RSS budget (idle) <= 30 MB, busy <= 80 MB.

The mock upstream runs on the HOST (127.0.0.1:$MockPort); the container
reaches it via host.docker.internal (Docker Desktop). The container config
points jevUrl at the host mock /jev for legs that run with the judge enabled;
the mock JEV counter proves whether real judge HTTP happened, and the
judge-disabled leg proves 0 posts with jevEnabled=false. No real judge and no
real provider is ever contacted: the only upstream is the loopback mock.

Forwarding-cost probe: after the main legs, the container's /healthz path is
timed host-side (30 sequential GETs on the published port) and compared to
30 sequential GETs on the host mock's /__stats (no forwarding). The delta is a
rough Docker Desktop port-forwarding + container round-trip figure, reported
separately from routing overhead (Opposite sign conventions noted in output).

Safety: container name is always dr-bench-throwaway, host port always 4242
(loopback publish 127.0.0.1:4242 -> container 4141). Data lives on a fresh
named volume dr-bench-<random>:/data, removed with the container in a finally
block. NEVER touches the live `duskrouter` container (port 4141, volume
project-duskrouter_duskrouter-data); never uses docker compose; never builds
an image. Refuses to run if dr-bench-throwaway already exists, if port 4242
is busy, or if the image is missing.

.PARAMETER Image
Image tag to bench. Default duskrouter:latest.

.PARAMETER Concurrency
Concurrent streams for direct/via/judge-disabled legs. Default 32.

.PARAMETER Turns
Tool-loop turns. Default 100.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench-docker.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench-docker.ps1 -Image duskrouter:latest
#>
[CmdletBinding()]
param(
  [string]$Image = 'duskrouter:latest',
  [int]$Concurrency = 32,
  [int]$Turns = 100
)

$ErrorActionPreference = 'Stop'
$Repo = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$ContainerName = 'dr-bench-throwaway'
$HostPort = 4242
$ContainerPort = 4141
$VolName = "dr-bench-" + [Guid]::NewGuid().ToString('N').Substring(0, 8)

function Free-Port {
  $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
  $l.Start(); $p = $l.LocalEndpoint.Port; $l.Stop(); $p
}
function Test-PortFree([int]$Port) {
  $l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $Port)
  try { $l.Start(); $l.Stop(); return $true } catch { return $false }
}
function Format-Ms($v) {
  if ($null -eq $v) { '<pending>' } else { '{0:N2}' -f [double]$v }
}
function Verdict($value, $budget, $unit) {
  if ($null -eq $value) { return 'PENDING' }
  if ([double]$value -lt [double]$budget) { "PASS (<$budget $unit)" } else { "MISS (>=$budget $unit)" }
}
function Get-Percentile([double[]]$Sorted, [double]$Pct) {
  if ($Sorted.Count -eq 0) { return $null }
  $rank = [Math]::Ceiling($Pct / 100.0 * $Sorted.Count)
  $idx = [Math]::Max(0, [Math]::Min($Sorted.Count - 1, [int]$rank - 1))
  $Sorted[$idx]
}
function Summarize([double[]]$A) {
  if ($A.Count -eq 0) { return @{ n = 0 } }
  $s = @($A | Sort-Object)
  $min = $s[0]; $max = $s[$s.Count - 1]
  return @{ n = $A.Count; p50 = Get-Percentile $s 50; p95 = Get-Percentile $s 95; p99 = Get-Percentile $s 99; min = $min; max = $max }
}

Write-Host "== DuskRouter container bench (throwaway) =="
Write-Host "repo: $Repo"
Write-Host "image: $Image  container: $ContainerName  host port: $HostPort  volume: $VolName"
Write-Host "cores (logical): $([Environment]::ProcessorCount)  host: $env:COMPUTERNAME"

# ---- preflight: never disturb the live container; refuse collisions ----
if (-not (Test-PortFree $HostPort)) { throw "host port $HostPort is busy - refusing to run (live container uses 4141; 4242 must be free)" }
$existing = (& docker ps -a --format '{{.Names}}' 2>&1 | Out-String)
if ($existing -match "(?m)^$([regex]::Escape($ContainerName))$") { throw "container $ContainerName already exists - refusing to run (remove it first)" }
$imgInfo = (& docker image inspect $Image --format '{{.Id}}|{{.Size}}' 2>&1 | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $imgInfo -match 'error|No such') { throw "image $Image not found locally - refusing to run (no build performed): $imgInfo" }
$imgId, $imgSizeB = $imgInfo -split '\|'
$imgSize = (& docker images $Image --format '{{.Size}}' 2>&1 | Out-String).Trim()
Write-Host "image id: $imgId  inspect-size: $imgSizeB B  docker-size: $imgSize"
$nodeV = (& node --version 2>&1 | Out-String).Trim()
$dockerV = (& docker version --format '{{.Client.Version}} / server {{.Server.Version}}' 2>&1 | Out-String).Trim()
Write-Host "node: $nodeV  docker: $dockerV"

$work = Join-Path $env:TEMP ("duskrouter-bench-docker-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force $work | Out-Null
$mockPort = Free-Port
$mockHost = 'host.docker.internal'

# ---- mock upstream + harness: verbatim method from scripts/bench.ps1 ----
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
  // PERF-HARNESS: streaming upstream must not Nagle small SSE
  // writes (measured ~15.6 ms Windows-tick stall per turn once
  // pooled connection warm — peer Nagle on mock, not router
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
// pinned conn/model ref 400s duskrouter_no_capacity before upstream.
// "Pinned" here = Auto session already pinned to tier (same session
// id across 32 streams), i.e. pin path latency budget names.
// Direct leg keeps mock model id (straight to mock, no router).
const pinBody = { model: 'Auto', stream: true, messages: [{ role: 'user', content: 'hi' }] };
const directBody = { model: 'testconn/simple-m', stream: true, messages: [{ role: 'user', content: 'hi' }] };
const toolBody = {
  model: 'Auto', stream: true,
  messages: [
    { role: 'system', content: 'sys' },
    { role: 'user', content: 'run it' },
    { role: 'assistant', content: null, tool_calls: [{ id: 'c1', type: 'function', function: { name: 'shell', arguments: '{"command":"x"}' } }] },
    { role: 'tool', content: 'ok' },
  ],
  tools: [{ type: 'function', function: { name: 'shell', parameters: {} } }],
};
// B35/B39: short no-tools ask lands in Title bucket (0 JEV calls).
// JEV wrapper leg is PRIMARY ask: carry tools array so purpose
// Primary holds and judge actually runs.
const primaryBody = { model: 'Auto', stream: true, messages: [{ role: 'user', content: 'explain please' }], tools: [{ type: 'function', function: { name: 'shell', parameters: {} } }] };

// ---- (a) direct baseline: 32 concurrent streams straight mock ----
await mockReset();
const directResults = await Promise.all(Array.from({ length: concurrency }, () =>
  streamOnce(`${mock}/v1/chat/completions`, directBody, { 'content-type': 'application/json' })));
const directTtft = directResults.filter((r) => r.ok).map((r) => r.ttft);
const directSpan = directResults.filter((r) => r.ok && r.span !== null).map((r) => r.span);
const directStatsAfter = await mockStats();

// ---- (a/b/c/d/e) via DuskRouter (container, published port) ----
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

// Paired overhead only both sides measured same streams.
// NOTE: first-request leg uses one shared session id, so
// via-minus-direct is single-flight JEV coalescing (one judge call
// serialized across batch), NOT routing overhead — see routingLeg.overhead
// for the judge-disabled pure-routing figure.
let overhead = null;
if (viaTtft.length === directTtft.length && viaTtft.length > 0) {
  overhead = summarize(viaTtft.map((v, i) => v - directTtft[i]));
}
const viaSse = summarize(viaSpan);
const directSse = summarize(directSpan);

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

// ---- (a2) pure routing overhead, judge-free: tool-loop leg minus
// sequential direct baseline (same shape, no DuskRouter in path). The
// tool leg is served from pin cache (jevPosts=0 asserted), so no
// judge HTTP time sits inside its TTFT: via-minus-direct here is
// DuskRouter's own resolve/weight/adapter/SSE/settle time. The direct
// leg above is 32-way concurrent, so it cannot pair this leg
// (sequential leg) — that subtraction would be a concurrency artifact;
// sequential direct is the like-for-like comparator.
await mockReset();
const directSeqTtft = [];
for (let i = 0; i < turns; i++) {
  const r = await streamOnce(`${mock}/v1/chat/completions`, directBody, { 'content-type': 'application/json' });
  if (r.ok) directSeqTtft.push(r.ttft);
}
let toolOverhead = null;
if (toolTtft.length > 0 && toolTtft.length === directSeqTtft.length) {
  toolOverhead = summarize(toolTtft.map((v, i) => v - directSeqTtft[i]));
}

// ---- (a3) pure routing overhead, judge-disabled: 32 concurrent Auto
// streams with jevEnabled=false (the PS host PUTs config between
// harness phases via the /__jev_off /__jev_on control paths below, which
// the host intercepts). No judge HTTP possible in this leg at all,
// so via-minus-direct is routing overhead under real concurrency.
let routingLeg = null;
try {
  // Signal PS host gate job to PUT jevEnabled=false (live, no
  // restart), then wait briefly for the config swap to land.
  const flagOff = process.env.BENCH_FLAG_OFF;
  if (flagOff) { fs.writeFileSync(flagOff, 'off'); }
  await new Promise((r) => setTimeout(r, 750));
  await mockReset();
  // Distinct session id per stream: SHARED session id serializes on
  // per-session lock (and single-flight judge when enabled), which is
  // coalescing, not routing. Distinct sessions = one user each,
  // real concurrent shape; judge HTTP off either way.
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
  directTtft: summarize(directTtft),
  directSse,
  directStats: directStatsAfter,
  viaStatus,
  viaHead,
  viaTtft: summarize(viaTtft),
  viaSse,
  overhead,
  judgeCoalescing: overhead,
  toolOverhead,
  toolTtft: summarize(toolTtft),
  directSeqTtft: summarize(directSeqTtft),
  routingLeg,
  upstreamWired,
  viaStats: viaStatsAfter,
  jevWrapper,
  jevPosts,
  toolLoop: { turns, ok: toolOk, fail: toolFail, jevPosts: toolStats.jev, chatPosts: toolStats.chat, firstError: firstToolError },
}, null, 2));
console.log('harness done', JSON.stringify({ upstreamWired, viaStatus, directN: directTtft.length, viaN: viaTtft.length }));
'@ | Set-Content -Encoding UTF8 $harness

$mockProc = $null
$containerStarted = $false
$gateJob = $null
$R = $null
$memIdle = $null
$memBusy = $null
$fwdProbe = $null
try {
  # ---- mock upstream on host ----
  $env:MOCK_PORT = "$mockPort"
  $mockProc = Start-Process -FilePath node -ArgumentList "`"$mockScript`"" -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $work 'mock-out.log') -RedirectStandardError (Join-Path $work 'mock-err.log')
  $mockReady = $false
  for ($i = 0; $i -lt 40; $i++) {
    try { $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$mockPort/__stats" -TimeoutSec 2; $mockReady = $true; break } catch { Start-Sleep -Milliseconds 250 }
  }
  if (-not $mockReady) { throw "mock upstream did not become ready on $mockPort" }
  Write-Host "mock upstream ready on 127.0.0.1:$mockPort (pid $($mockProc.Id))"

  $upstreamBase = "http://$mockHost`:$mockPort"
  Write-Host "container upstream: $upstreamBase (loopback mock only)"

  # ---- throwaway container (fresh volume, loopback publish) ----
  Write-Host "starting throwaway container $ContainerName from $Image on 127.0.0.1:$HostPort ..."
  $runOut = (& docker run -d --name $ContainerName `
      --user "65532:65532" `
      -p "127.0.0.1:${HostPort}:$ContainerPort" `
      -v "${VolName}:/data" `
      -e "DUSKROUTER_LISTEN=0.0.0.0:$ContainerPort" `
      -e "DUSKROUTER_DATA_DIR=/data" `
      -e "TZ=America/New_York" `
      -e "RUST_LOG=info" `
      --add-host "$mockHost`:host-gateway" `
      $Image 2>&1 | Out-String).Trim()
  if ($LASTEXITCODE -ne 0 -or -not $runOut) { throw "docker run failed: $runOut" }
  $containerStarted = $true
  Write-Host "container id: $runOut"

  $contReady = $false
  for ($i = 0; $i -lt 60; $i++) {
    try {
      $h = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$HostPort/healthz" -TimeoutSec 2
      if ($h.StatusCode -eq 200) { $contReady = $true; break }
    } catch { Start-Sleep -Milliseconds 500 }
  }
  if (-not $contReady) {
    $logs = (& docker logs $ContainerName 2>&1 | Out-String)
    throw "throwaway container did not become ready on $HostPort`n$logs"
  }
  Write-Host "container ready on 127.0.0.1:$HostPort/healthz"

  # Idle memory before bootstrap traffic.
  $memIdle = (& docker stats --no-stream --format '{{.MemUsage}}' $ContainerName 2>&1 | Out-String).Trim()

  # ---- bootstrap admin (one-time token in volume -> master key) ----
  # Token lives at /data/setup-token inside the throwaway volume. The
  # distroless image has no shell/cat (exec fails rc127), so copy the
  # file out host-side with `docker cp` (engine-side, no exec) and read
  # it from disk. Token value is never printed.
  $tokenFile = Join-Path $work 'setup-token.txt'
  $token = $null
  for ($i = 0; $i -lt 20; $i++) {
    $null = (& docker cp "${ContainerName}:/data/setup-token" $tokenFile 2>&1 | Out-String)
    if ($LASTEXITCODE -eq 0 -and (Test-Path $tokenFile)) {
      $t = (Get-Content $tokenFile -Raw).Trim()
      if ($t) { $token = $t; break }
    }
    Start-Sleep -Milliseconds 500
  }
  if (-not $token) { throw "could not read setup-token from throwaway container volume (docker cp)" }
  $bootBody = @{ token = $token; username = 'bench-admin'; password = 'bench-password-123' } | ConvertTo-Json
  $boot = Invoke-WebRequest -UseBasicParsing -Method Post -Uri "http://127.0.0.1:$HostPort/api/auth/bootstrap" -ContentType 'application/json' -Body $bootBody -TimeoutSec 20
  $master = ($boot.Content | ConvertFrom-Json).masterKey
  if (-not $master) { throw "bootstrap returned no masterKey" }

  # ---- PUT bench config: mock-only upstream + mock judge, never real ----
  $putBodyObj = @{
    duskrouter = @{
      connections = @{ testconn = @{ type = 'openai-compat'; baseUrl = $upstreamBase } }
      maxFailoverAttempts = 4; firstChunkTimeoutMs = 60000
      jevUrl = "$upstreamBase/jev"; jevEnabled = $true; jevModel = 'bench-mock'
      jevTimeoutMs = 2000; jevMaxInFlight = 1
      auxiliaryModel = 'testconn/simple-m'; compactionModel = 'testconn/simple-m'
    }
    auto = @{ mode = 'enforce'; tiers = @{ SIMPLE = @('testconn/simple-m'); MEDIUM = @('testconn/med-m'); COMPLEX = @('testconn/complex-m'); REASONING = @('testconn/reason-m') } }
    routes = @{ explorer = @('testconn/med-m'); implementer = @('testconn/med-m') }
  }
  $putBody = $putBodyObj | ConvertTo-Json -Depth 8
  $put = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$HostPort/api/config" -Headers @{ Authorization = "Bearer $master" } -ContentType 'application/json' -Body $putBody -TimeoutSec 20
  Write-Host "config PUT status: $($put.StatusCode) (upstream=$upstreamBase jev=$upstreamBase/jev jevEnabled=true)"

  # ---- harness + judge gate job (flag file -> live config PUT) ----
  $masterFile = Join-Path $work 'master.txt'
  $master | Set-Content -Encoding UTF8 $masterFile
  $env:BENCH_MASTER_FILE = $masterFile
  $outJson = Join-Path $work 'results.json'
  $flagOff = Join-Path $work 'jev-off.flag'
  function Set-JevEnabled([bool]$Enabled) {
    $body = @{ duskrouter = @{ jevEnabled = $Enabled } } | ConvertTo-Json -Depth 6
    $null = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$HostPort/api/config" -Headers @{ Authorization = "Bearer $master" } -ContentType 'application/json' -Body $body -TimeoutSec 20
  }
  $gateJob = Start-Job -ScriptBlock {
    param($FlagOff, $Port, $Master)
    function Set-J($en) {
      $b = @{ duskrouter = @{ jevEnabled = $en } } | ConvertTo-Json -Depth 6
      $null = Invoke-WebRequest -UseBasicParsing -Method Put -Uri "http://127.0.0.1:$Port/api/config" -Headers @{ Authorization = "Bearer $Master" } -ContentType 'application/json' -Body $b -TimeoutSec 20
    }
    $off = $false
    while ($true) {
      $present = Test-Path $FlagOff
      if ($present -and -not $off) { Set-J $false; $off = $true }
      elseif (-not $present -and $off) { Set-J $true; $off = $false }
      Start-Sleep -Milliseconds 50
    }
  } -ArgumentList $flagOff, $HostPort, $master
  $env:BENCH_FLAG_OFF = $flagOff
  $harnessOut = (& node $harness $HostPort $mockPort $Concurrency $Turns $outJson 2>&1 | Out-String)
  if ($gateJob) { Stop-Job $gateJob -ErrorAction SilentlyContinue; Remove-Job $gateJob -Force -ErrorAction SilentlyContinue; $gateJob = $null }
  try { Set-JevEnabled $true } catch { Write-Host "WARN restore jevEnabled=true failed: $_" }
  Write-Host $harnessOut
  if ($LASTEXITCODE -ne 0) { throw "harness failed (exit $LASTEXITCODE)" }
  $rawJson = Get-Content $outJson -Raw
  $R = $rawJson | ConvertFrom-Json
  if (-not $R.directTtft) { $R = $rawJson | ConvertFrom-Json }
  Write-Host "harness parsed: directN=$($R.directTtft.n) viaN=$($R.viaTtft.n) toolJev=$($R.toolLoop.jevPosts)"

  # Busy memory right after harness load (before teardown).
  $memBusy = (& docker stats --no-stream --format '{{.MemUsage}}' $ContainerName 2>&1 | Out-String).Trim()

  # ---- forwarding-cost probe: container /healthz vs host mock loopback ----
  $probeN = 30
  $contTimes = @()
  for ($i = 0; $i -lt $probeN; $i++) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try { $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$HostPort/healthz" -TimeoutSec 5 } catch {}
    $sw.Stop(); $contTimes += $sw.Elapsed.TotalMilliseconds
  }
  $mockTimes = @()
  for ($i = 0; $i -lt $probeN; $i++) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try { $null = Invoke-WebRequest -UseBasicParsing "http://127.0.0.1:$mockPort/__stats" -TimeoutSec 5 } catch {}
    $sw.Stop(); $mockTimes += $sw.Elapsed.TotalMilliseconds
  }
  $cs = Summarize ([double[]]$contTimes)
  $ms = Summarize ([double[]]$mockTimes)
  $fwdProbe = @{
    n = $probeN
    containerHealthz = $cs
    hostMockStats = $ms
    deltaP50 = $(if ($null -ne $cs.p50 -and $null -ne $ms.p50) { [double]$cs.p50 - [double]$ms.p50 } else { $null })
    deltaP99 = $(if ($null -ne $cs.p99 -and $null -ne $ms.p99) { [double]$cs.p99 - [double]$ms.p99 } else { $null })
  }
  Write-Host "forwarding probe: container /healthz p50=$($cs.p50) ms p99=$($cs.p99) ms | host mock loopback p50=$($ms.p50) ms p99=$($ms.p99) ms | delta p50=$($fwdProbe.deltaP50) ms p99=$($fwdProbe.deltaP99) ms"
} finally {
  if ($gateJob) { Stop-Job $gateJob -ErrorAction SilentlyContinue; Remove-Job $gateJob -Force -ErrorAction SilentlyContinue }
  $null = (& docker rm -f $ContainerName 2>&1 | Out-String)
  $null = (& docker volume rm $VolName 2>&1 | Out-String)
  if ($mockProc -and -not $mockProc.HasExited) { Stop-Process -Id $mockProc.Id -Force -ErrorAction SilentlyContinue }
}

if (-not $R) { throw "no harness results produced" }

# ---- budget table ----
$rtP50 = $null; $rtP99 = $null
if ($R.toolOverhead) { $rtP50 = $R.toolOverhead.p50; $rtP99 = $R.toolOverhead.p99 }
$rlP50 = $null; $rlP99 = $null
if ($R.routingLeg -and $R.routingLeg.overhead) { $rlP50 = $R.routingLeg.overhead.p50; $rlP99 = $R.routingLeg.overhead.p99 }
$jcP50 = $null; $jcP99 = $null
if ($R.judgeCoalescing) { $jcP50 = $R.judgeCoalescing.p50; $jcP99 = $R.judgeCoalescing.p99 }
$sseP99 = $null
if ($R.viaSse) { $sseP99 = $R.viaSse.p99 }
$jevW = $null
if ($R.jevWrapper) { $jevW = $R.jevWrapper.wrapperMs }
$toolJev = $null
if ($R.toolLoop) { $toolJev = $R.toolLoop.jevPosts }

Write-Host "`n=== Container budget table (image $Image) ==="
Write-Host ("{0,-58} {1,16} {2,16} {3}" -f 'Metric', 'Measured', 'Budget', 'Verdict')
$rows = @(
  @("Routing overhead p50 (tool-loop, judge-free, vs sequential direct)", (Format-Ms $rtP50), '(info)', 'info'),
  @("Routing overhead p99 (tool-loop, judge-free, vs sequential direct)", (Format-Ms $rtP99), '< 10 ms', (Verdict $rtP99 10 'ms')),
  @("Routing overhead p50 (Auto 32 concurrent, jevEnabled=false)", (Format-Ms $rlP50), '(info)', 'info'),
  @("Routing overhead p99 (Auto 32 concurrent, jevEnabled=false)", (Format-Ms $rlP99), '< 10 ms', (Verdict $rlP99 10 'ms')),
  @("First-request judge coalescing p50 (32 Auto, shared session; not routing)", (Format-Ms $jcP50), '(info)', '= judge HTTP'),
  @("First-request judge coalescing p99 (32 Auto, shared session; not routing)", (Format-Ms $jcP99), '(info)', '= judge HTTP'),
  @("SSE first-to-last-delta p99 (via container, 32 streams)", (Format-Ms $sseP99), '<= 3 ms', $(if ($null -ne $sseP99 -and $sseP99 -le 3) { 'PASS (<=3 ms)' } elseif ($null -ne $sseP99) { 'MISS (>3 ms)' } else { 'PENDING' })),
  @("JEV wrapper overhead excl. mock latency", (Format-Ms $jevW), '<= 5 ms', $(if ($null -ne $jevW -and $jevW -le 5) { 'PASS (<=5 ms)' } elseif ($null -ne $jevW) { 'MISS (>5 ms)' } else { 'PENDING' })),
  @("Tool-loop JEV posts over $Turns turns (budget 0)", $(if ($null -ne $toolJev) { "$toolJev posts" } else { '<pending>' }), '0 posts', $(if ($null -ne $toolJev -and $toolJev -eq 0) { 'PASS' } elseif ($null -ne $toolJev) { 'MISS' } else { 'PENDING' })),
  @("Container memory idle (docker stats)", $(if ($memIdle) { $memIdle } else { '<pending>' }), '<= 30 MiB', 'see value'),
  @("Container memory busy (docker stats, post-harness)", $(if ($memBusy) { $memBusy } else { '<pending>' }), '<= 80 MiB', 'see value')
)
foreach ($row in $rows) { Write-Host ("{0,-58} {1,16} {2,16} {3}" -f $row[0], $row[1], $row[2], $row[3]) }
Write-Host "Direct TTFT (32 concurrent, n=$($R.directTtft.n)): p50=$(Format-Ms $R.directTtft.p50) ms p95=$(Format-Ms $R.directTtft.p95) ms p99=$(Format-Ms $R.directTtft.p99) ms"
if ($R.viaTtft -and $R.viaTtft.n -gt 0) { Write-Host "Via container TTFT (32 streams, n=$($R.viaTtft.n)): p50=$(Format-Ms $R.viaTtft.p50) ms p95=$(Format-Ms $R.viaTtft.p95) ms p99=$(Format-Ms $R.viaTtft.p99) ms" } else { Write-Host "Via container TTFT: <measured-pending: not wired or no successful streams>" }
Write-Host "Direct SSE p99: $(Format-Ms $R.directSse.p99) ms (n=$($R.directSse.n)) | Via SSE p99: $(Format-Ms $R.viaSse.p99) ms (n=$($R.viaSse.n))"
Write-Host "Docker image $Image size: $imgSize (inspect $imgSizeB B, id $imgId)"
Write-Host "Container memory idle: $(if ($memIdle) { $memIdle } else { '<pending>' }) | busy: $(if ($memBusy) { $memBusy } else { '<pending>' })"
Write-Host "Tool loop: ok=$($R.toolLoop.ok) fail=$($R.toolLoop.fail) jevPosts=$($R.toolLoop.jevPosts) chatPosts=$($R.toolLoop.chatPosts) firstError=$($R.toolLoop.firstError | ConvertTo-Json -Compress)"
if ($R.toolTtft) { Write-Host "Tool-loop TTFT (via container, judge-free): p50=$(Format-Ms $R.toolTtft.p50) ms p95=$(Format-Ms $R.toolTtft.p95) ms p99=$(Format-Ms $R.toolTtft.p99) ms n=$($R.toolTtft.n)" }
if ($R.directSeqTtft) { Write-Host "Direct sequential TTFT baseline: p50=$(Format-Ms $R.directSeqTtft.p50) ms p95=$(Format-Ms $R.directSeqTtft.p95) ms p99=$(Format-Ms $R.directSeqTtft.p99) ms n=$($R.directSeqTtft.n)" }
if ($R.routingLeg) { Write-Host "Judge-disabled leg (Auto $Concurrency concurrent, jevEnabled=false): ok=$($R.routingLeg.n) jevPosts=$($R.routingLeg.jevPosts) chatPosts=$($R.routingLeg.chatPosts) ttftP50=$(Format-Ms $R.routingLeg.ttft.p50) ms overheadP50=$(Format-Ms $R.routingLeg.overhead.p50) ms" }
if ($R.judgeCoalescing) { Write-Host "First-request judge coalescing (shared session, $Concurrency concurrent): p50=$(Format-Ms $R.judgeCoalescing.p50) ms p99=$(Format-Ms $R.judgeCoalescing.p99) ms -- judge HTTP time, not routing overhead" }
if ($fwdProbe) { Write-Host "Forwarding probe (n=$($fwdProbe.n)): container /healthz p50=$(Format-Ms $fwdProbe.containerHealthz.p50) ms p99=$(Format-Ms $fwdProbe.containerHealthz.p99) ms | host mock /__stats p50=$(Format-Ms $fwdProbe.hostMockStats.p50) ms p99=$(Format-Ms $fwdProbe.hostMockStats.p99) ms | delta p50=$(Format-Ms $fwdProbe.deltaP50) ms p99=$(Format-Ms $fwdProbe.deltaP99) ms (port-forward + container RT, separate from routing overhead)" }

# ---- JSON sidecar ----
$nowEastern = [System.TimeZoneInfo]::ConvertTimeFromUtc([DateTime]::UtcNow, [System.TimeZoneInfo]::FindSystemTimeZoneById('Eastern Standard Time'))
$summary = @{
  image = $Image
  imageId = $imgId
  imageSizeDocker = $imgSize
  imageSizeInspectBytes = $imgSizeB
  hostPort = $HostPort
  containerPort = $ContainerPort
  containerName = $ContainerName
  volume = $VolName
  concurrency = $Concurrency
  turns = $Turns
  nodeVersion = $nodeV
  dockerVersion = $dockerV
  coresLogical = [Environment]::ProcessorCount
  host = $env:COMPUTERNAME
  runUtc = ([DateTime]::UtcNow).ToString('o')
  runEastern = $nowEastern.ToString('yyyy-MM-dd HH:mm:ss') + ' America/New_York'
  containerMemIdle = $memIdle
  containerMemBusy = $memBusy
  forwardingProbe = $fwdProbe
  directTtft = $R.directTtft
  directSse = $R.directSse
  directStats = $R.directStats
  viaStatus = $R.viaStatus
  viaHead = $R.viaHead
  viaTtft = $R.viaTtft
  viaSse = $R.viaSse
  overhead = $R.overhead
  judgeCoalescing = $R.judgeCoalescing
  toolOverhead = $R.toolOverhead
  toolTtft = $R.toolTtft
  directSeqTtft = $R.directSeqTtft
  routingLeg = $R.routingLeg
  upstreamWired = $R.upstreamWired
  viaStats = $R.viaStats
  jevWrapper = $R.jevWrapper
  jevPosts = $R.jevPosts
  toolLoop = $R.toolLoop
  budgets = @{ routingP99Ms = 10; sseP99Ms = 3; jevWrapperMs = 5; toolJevPosts = 0 }
}
$outPath = Join-Path $Repo 'bench-docker-results.json'
$summary | ConvertTo-Json -Depth 8 | Set-Content $outPath -Encoding UTF8
Write-Host "JSON sidecar: $outPath"
Write-Host "Throwaway container $ContainerName and volume $VolName removed in finally block; live container untouched."
