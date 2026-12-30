param(
    [int]$Port = 14183,
    [string]$WorkDir = "C:\Users\<user>\AppData\Local\Temp\opencode\dr-simplify\wizard-accept-work"
)
$ErrorActionPreference = "Stop"

$base = "http://127.0.0.1:$Port"
$dataDir = Join-Path $WorkDir "data"
$bin = Join-Path $PSScriptRoot "..\target\debug\duskrouter.exe"

if (Test-Path $WorkDir) { Remove-Item -Recurse -Force $WorkDir }
New-Item -ItemType Directory -Force -Path $dataDir | Out-Null

# --- dummy upstream (OpenAI-compatible) on 14184 ---
$upstreamScript = @'
const http = require("http");
const server = http.createServer((req, res) => {
  let body = "";
  req.on("data", c => body += c);
  req.on("end", () => {
    if (req.url.includes("/models")) {
      res.writeHead(200, {"Content-Type":"application/json"});
      res.end(JSON.stringify({object:"list", data:[{id:"dummy-1", object:"model"}]}));
    } else if (req.url.includes("/chat/completions")) {
      res.writeHead(200, {"Content-Type":"application/json"});
      res.end(JSON.stringify({id:"chatcmpl-dummy", object:"chat.completion", created:1, model:"dummy-1",
        choices:[{index:0, message:{role:"assistant", content:"dummy-ok"}, finish_reason:"stop"}],
        usage:{prompt_tokens:3, completion_tokens:2, total_tokens:5}}));
    } else { res.writeHead(404); res.end("{}"); }
  });
});
server.listen(14184, "127.0.0.1");
'@
$upstreamJs = Join-Path $WorkDir "dummy-upstream.js"
Set-Content -Path $upstreamJs -Value $upstreamScript -Encoding UTF8
$nodeProc = Start-Process -FilePath "node" -ArgumentList @($upstreamJs) -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 1

# --- server ---
$env:DUSKROUTER_DATA_DIR = $dataDir
$env:RUST_LOG = "warn"
$serverProc = Start-Process -FilePath $bin -ArgumentList @("serve", "--listen", "127.0.0.1:$Port") -PassThru -WindowStyle Hidden
try {
    $healthy = $false
    for ($i = 0; $i -lt 30; $i++) {
        Start-Sleep -Milliseconds 500
        try { $r = Invoke-WebRequest -Uri "$base/healthz" -UseBasicParsing -TimeoutSec 2; if ($r.StatusCode -eq 200) { $healthy = $true; break } } catch {}
    }
    if (-not $healthy) { throw "server did not become healthy" }
    Write-Host "healthz OK"

    $session = New-Object Microsoft.PowerShell.Commands.WebRequestSession

    # --- sign-out hidden pre-bootstrap ---
    $setup = Invoke-WebRequest -Uri "$base/gui/wizard" -WebSession $session -UseBasicParsing
    if ($setup.Content -match "Sign out") { throw "FAIL: Sign out visible pre-bootstrap" }
    Write-Host "sign-out hidden pre-bootstrap OK"

    # --- bootstrap: create master ---
    $token = (Get-Content (Join-Path $dataDir "setup-token") -Raw).Trim()
    $master = Invoke-RestMethod -Uri "$base/api/auth/bootstrap" -Method Post -ContentType "application/json" -Body (@{ token = $token; username = "admin"; password = "test-password-123" } | ConvertTo-Json)
    $masterKey = $master.masterKey
    if (-not $masterKey) { $masterKey = $master.key }
    Write-Host ("bootstrap OK (master …" + ($masterKey.Substring([Math]::Max(0,$masterKey.Length-4))) + ")")

    # --- GUI login (enables wizard pages) ---
    $loginResp = Invoke-WebRequest -Uri "$base/gui/login" -Method Post -WebSession $session -ContentType "application/x-www-form-urlencoded" -Body "username=admin&password=test-password-123" -UseBasicParsing
    Write-Host ("gui login status=" + $loginResp.StatusCode)

    # --- wizard step 2 screenshot-ish checks: no 8000 prefill, details open ---
    $wiz2 = Invoke-WebRequest -Uri "$base/gui/wizard?step=2" -WebSession $session -UseBasicParsing
    if ($wiz2.Content -match "127\.0\.0\.1:8000") { throw "FAIL: 8000 prefill present" }
    if ($wiz2.Content -notmatch "<details[^>]*open") { throw "FAIL: add-connection details not open" }
    Write-Host "wizard step2: no 8000 prefill, details open OK"

    # --- add dummy connection (custom type, dummy upstream key) ---
    $connBody = @{ type = "custom"; name = "Dummy LLM"; baseUrl = "http://127.0.0.1:14184/v1"; apiKey = "sk-dummy-upstream-key" } | ConvertTo-Json
    $conn = Invoke-RestMethod -Uri "$base/api/providers" -Method Post -Headers @{ Authorization = "Bearer $masterKey" } -ContentType "application/json" -Body $connBody
    $connId = $conn.id
    Write-Host "connection added: $connId"

    # refresh catalog so seed has a real model
    try { Invoke-RestMethod -Uri "$base/api/providers/$connId/models/refresh" -Method Post -Headers @{ Authorization = "Bearer $masterKey" } -ContentType "application/json" -Body "{}" | Out-Null } catch { Write-Host "refresh warn: $_" }

    # --- create chat key via wizard finish semantics (lowercase profile) ---
    $keyResp = Invoke-RestMethod -Uri "$base/api/keys" -Method Post -Headers @{ Authorization = "Bearer $masterKey" } -ContentType "application/json" -Body (@{ name = "wizard-chat"; profile = "chat" } | ConvertTo-Json)
    $chatKey = $keyResp.key
    Write-Host ("chat key created profile=" + $keyResp.profile + " …" + $chatKey.Substring([Math]::Max(0,$chatKey.Length-4)))

    # --- seed Auto via the config API (same write path the wizard uses) ---
    # GUI/API save goes through set_config_value, which is what makes
    # the tiers live; a hand-written config.json is not re-polled.
    $ref = "$connId/dummy-1"
    $seedBody = @{ auto = @{ tiers = [pscustomobject]@{ SIMPLE = @($ref); MEDIUM = @($ref); COMPLEX = @($ref); REASONING = @($ref) } } } | ConvertTo-Json -Depth 10
    Invoke-RestMethod -Uri "$base/api/config" -Method Put -Headers @{ Authorization = "Bearer $masterKey" } -ContentType "application/json" -Body $seedBody | Out-Null
    Write-Host "Auto seeded via API ($ref)"

    # --- chat on Auto ---
    $chatBody = @{ model = "Auto"; messages = @(@{ role = "user"; content = "say hi" }) } | ConvertTo-Json -Depth 5
    $autoResp = Invoke-WebRequest -Uri "$base/v1/chat/completions" -Method Post -Headers @{ Authorization = "Bearer $chatKey" } -ContentType "application/json" -Body $chatBody -UseBasicParsing
    Write-Host ("Auto chat status=" + $autoResp.StatusCode)
    $autoJson = $autoResp.Content | ConvertFrom-Json
    Write-Host ("Auto reply: " + $autoJson.choices[0].message.content)

    # --- chat on lead-agent-router ---
    # The wizard's connection must be offered in the lead seed. The
    # GUI routers page overlays connection refs onto virtual seeds;
    # save the seed through the real routers-save POST (needs the
    # session CSRF from the routers page) so the overlay persists.
    $routersPage = Invoke-WebRequest -Uri "$base/gui/routers?router=lead-agent-router" -WebSession $session -UseBasicParsing
    $csrfMatch = [regex]::Match($routersPage.Content, 'name="_csrf" value="([^"]+)"')
    if (-not $csrfMatch.Success) { throw "routers page CSRF not found" }
    $csrf = $csrfMatch.Groups[1].Value
    $saveBody = "_csrf=$csrf&router_key=lead-agent-router&mode=shadow&rule=choice&name=Lead-Agent-Router&conn_form_present=1&line.SIMPLE.0=$([uri]::EscapeDataString($ref))&line.MEDIUM.0=$([uri]::EscapeDataString($ref))&line.COMPLEX.0=$([uri]::EscapeDataString($ref))&line.REASONING.0=$([uri]::EscapeDataString($ref))"
    $saveResp = Invoke-WebRequest -Uri "$base/gui/routers/save" -Method Post -WebSession $session -ContentType "application/x-www-form-urlencoded" -Body $saveBody -UseBasicParsing
    Write-Host ("lead seed save status=" + $saveResp.StatusCode)
    $leadBody = @{ model = "duskrouter/lead-agent-router"; messages = @(@{ role = "user"; content = "say hi" }) } | ConvertTo-Json -Depth 5
    try {
        $leadResp = Invoke-WebRequest -Uri "$base/v1/chat/completions" -Method Post -Headers @{ Authorization = "Bearer $chatKey" } -ContentType "application/json" -Body $leadBody -UseBasicParsing
        Write-Host ("lead chat status=" + $leadResp.StatusCode)
    } catch {
        Write-Host ("lead chat FAILED (expected until seed overlay/persist): " + $_.Exception.Message)
        if ($_.ErrorDetails.Message) { Write-Host $_.ErrorDetails.Message }
    }

    Write-Host "WALK DONE"
}
finally {
    if ($serverProc) { Stop-Process -Id $serverProc.Id -Force -ErrorAction SilentlyContinue }
    if ($nodeProc) { Stop-Process -Id $nodeProc.Id -Force -ErrorAction SilentlyContinue }
}
