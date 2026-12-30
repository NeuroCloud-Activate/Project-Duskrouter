#Requires -Version 5.1
<#
.SYNOPSIS
  Install/update the DuskRouter provider in an OpenCode JSONC config.

.DESCRIPTION
  Adds (or replaces in place) the `duskrouter` entry in the top-level
  `providers` container (v2). If the file already has a singular `provider`
  container it is updated instead - both containers are never created
  (plan Task 27 / global constraint line 35).

  The config is edited as text with a char scanner that tracks strings,
  escapes and comments, so comments, trailing commas, `http://` inside
  strings, and a UTF-8 BOM survive byte-for-byte outside the injected
  block. ConvertFrom-Json is never used (it would break on JSONC and on
  Windows PowerShell 5.1).

  Without -Apply this is a dry run (preview only, writes nothing).
  -WhatIf (via SupportsShouldProcess) makes even -Apply a dry run.
  Before a real write a backup `<config>.bak-duskrouter-<yyyyMMdd-HHmmss>`
  (America/New_York) is copied next to the config. A second run with the
  same key is a no-op. The API key is never printed in full - only
  `sk-dkr-...<last4>` (or `sk-dkr-...` when shorter) appears in output.

.PARAMETER ConfigPath
  Path to the OpenCode config to edit. Defaults to
  `%USERPROFILE%\.config\opencode\opencode.jsonc`.

.PARAMETER ApiKey
  DuskRouter client key (virtual key recommended; master key also
  works for chat). Precedence: -ApiKey, then $env:DUSKROUTER_API_KEY,
  then an interactive Read-Host -AsSecureString prompt.

.PARAMETER BaseUrl
  settings.baseURL for the provider block (default
  http://127.0.0.1:4141/v1). Pass the PC LAN address
  (http://<PC-LAN-IP>:4141/v1) from another LAN device.

.PARAMETER ContextLimit
  limit.context for each emitted model (default 256000; plan Task 27 says
  "smallest enabled tier window or override" - the script cannot know the
  enabled tiers, so this is the override knob, defaulting to the DR7 /
  decisions SS14.1 example value).

.PARAMETER Apply
  Actually write the change (backup first). Without it: preview only.

.EXAMPLE
  .\connect-opencode.ps1 -ConfigPath .\opencode.jsonc
  .\connect-opencode.ps1 -ConfigPath .\opencode.jsonc -Apply

.EXAMPLE
  $env:DUSKROUTER_API_KEY = 'sk-dkr-...'
  .\connect-opencode.ps1 -Apply
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$ConfigPath = (Join-Path $HOME '.config\opencode\opencode.jsonc'),
    [string]$ApiKey,
    [string]$BaseUrl = 'http://127.0.0.1:4141/v1',
    [int]$ContextLimit = 256000,
    [string]$DirectModelsJson = '',
    [switch]$Apply
)

$ErrorActionPreference = 'Stop'

# --------------------------------------------------------------------------
# small helpers (5.1-safe: no ternary, no ??, no -Depth anywhere)
# --------------------------------------------------------------------------
function Format-MaskedKey([string]$Key) {
    if ([string]::IsNullOrEmpty($Key)) { return 'sk-dkr-...' }
    if ($Key.Length -gt 4) { return 'sk-dkr-...' + $Key.Substring($Key.Length - 4) }
    return 'sk-dkr-...'
}

function ConvertTo-SecurePlain([Security.SecureString]$Secure) {
    if ($null -eq $Secure) { return $null }
    $ptr = [System.Runtime.InteropServices.Marshal]::SecureStringToBSTR($Secure)
    try { return [System.Runtime.InteropServices.Marshal]::PtrToStringBSTR($ptr) }
    finally { [System.Runtime.InteropServices.Marshal]::ZeroFreeBSTR($ptr) }
}

function Get-UnixTimeSeconds {
    $epoch = New-Object DateTimeOffset 1970, 1, 1, 0, 0, 0, ([TimeSpan]::Zero)
    return [long][Math]::Floor(([DateTimeOffset]::UtcNow - $epoch).TotalSeconds)
}

# --------------------------------------------------------------------------
# JSONC-safe text scanner.
# Skip-Trivia moves past whitespace + // and /* */ comments only OUTSIDE
# strings, so `http://` inside a string or a comment marker inside a string
# is preserved verbatim. Strings are always consumed with escape handling.
# --------------------------------------------------------------------------
function Skip-Trivia([string]$Text, [int]$Idx) {
    while ($Idx -lt $Text.Length) {
        $c = $Text[$Idx]
        if ($c -eq ' ' -or $c -eq "`t" -or $c -eq "`r" -or $c -eq "`n") { $Idx++; continue }
        if ($c -eq '/' -and ($Idx + 1) -lt $Text.Length -and $Text[$Idx + 1] -eq '/') {
            while ($Idx -lt $Text.Length -and $Text[$Idx] -ne "`n") { $Idx++ }
            continue
        }
        if ($c -eq '/' -and ($Idx + 1) -lt $Text.Length -and $Text[$Idx + 1] -eq '*') {
            $Idx += 2
            while (($Idx + 1) -lt $Text.Length -and -not ($Text[$Idx] -eq '*' -and $Text[$Idx + 1] -eq '/')) { $Idx++ }
            $Idx += 2
            continue
        }
        break
    }
    return $Idx
}

function Read-JsonString([string]$Text, [int]$Start) {
    # $Text[$Start] must be '"'. Returns @{ Value; End } (End = index after '"').
    $sb = New-Object System.Text.StringBuilder
    $i = $Start + 1
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '\') {
            if (($i + 1) -lt $Text.Length) {
                $n = $Text[$i + 1]
                switch ($n) {
                    'n'  { [void]$sb.Append("`n") }
                    'r'  { [void]$sb.Append("`r") }
                    't'  { [void]$sb.Append("`t") }
                    'b'  { [void]$sb.Append("`b") }
                    'f'  { [void]$sb.Append("`f") }
                    '/'  { [void]$sb.Append('/') }
                    '\'  { [void]$sb.Append('\') }
                    '"'  { [void]$sb.Append('"') }
                    'u'  {
                        if (($i + 5) -lt $Text.Length) {
                            $hex = $Text.Substring($i + 2, 4)
                            $code = 0
                            if ([int]::TryParse($hex, [System.Globalization.NumberStyles]::AllowHexSpecifier, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$code)) {
                                [void]$sb.Append([char]$code)
                            }
                            $i += 4
                        }
                    }
                    default { [void]$sb.Append($n) }
                }
                $i += 2
                continue
            }
            $i++
            continue
        }
        if ($c -eq '"') { $i++; break }
        [void]$sb.Append($c)
        $i++
    }
    return @{ Value = $sb.ToString(); End = $i }
}

function Find-MatchingClose([string]$Text, [int]$OpenIdx) {
    $depth = 0
    $i = $OpenIdx
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '"') { $i = (Read-JsonString $Text $i).End; continue }
        if ($c -eq '/' -and ($i + 1) -lt $Text.Length -and ($Text[$i + 1] -eq '/' -or $Text[$i + 1] -eq '*')) {
            $i = Skip-Trivia $Text $i; continue
        }
        if ($c -eq '{' -or $c -eq '[') { $depth++ }
        elseif ($c -eq '}' -or $c -eq ']') {
            $depth--
            if ($depth -eq 0) { return $i }
        }
        $i++
    }
    return -1
}

function Get-ObjectEntries([string]$Text, [int]$OpenIdx) {
    # Direct key entries of the object whose '{' is at $OpenIdx.
    # Each entry: Key, KeyStart, ValueStart, ValueEnd (last char of value).
    $entries = @()
    $i = $OpenIdx + 1
    $depth = 0
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '"') {
            $start = $i
            $s = Read-JsonString $Text $i
            $i = $s.End
            if ($depth -eq 0) {
                $j = Skip-Trivia $Text $i
                if ($j -lt $Text.Length -and $Text[$j] -eq ':') {
                    $vs = Skip-Trivia $Text ($j + 1)
                    $ve = $vs
                    if ($vs -lt $Text.Length) {
                        $vc = $Text[$vs]
                        if ($vc -eq '{' -or $vc -eq '[') {
                            $ve = Find-MatchingClose $Text $vs
                            if ($ve -lt 0) { $ve = $vs }
                        }
                        elseif ($vc -eq '"') {
                            $ve = (Read-JsonString $Text $vs).End - 1
                        }
                        else {
                            $k = $vs
                            while ($k -lt $Text.Length -and $Text[$k] -ne ',' -and $Text[$k] -ne '}' -and $Text[$k] -ne ']' -and $Text[$k] -ne "`n") { $k++ }
                            $ve = $k - 1
                            while ($ve -ge $vs -and ($Text[$ve] -eq ' ' -or $Text[$ve] -eq "`t" -or $Text[$ve] -eq "`r")) { $ve-- }
                        }
                    }
                    $entries += [pscustomobject]@{ Key = $s.Value; KeyStart = $start; ValueStart = $vs; ValueEnd = $ve }
                }
            }
            continue
        }
        if ($c -eq '/' -and ($i + 1) -lt $Text.Length -and ($Text[$i + 1] -eq '/' -or $Text[$i + 1] -eq '*')) {
            $i = Skip-Trivia $Text $i; continue
        }
        if ($c -eq '{' -or $c -eq '[') { $depth++; $i++; continue }
        if ($c -eq '}' -or $c -eq ']') {
            if ($depth -eq 0) { break }
            $depth--; $i++; continue
        }
        $i++
    }
    return $entries
}

function Find-Entry([string]$Text, [int]$OpenIdx, [string]$Key) {
    if ($OpenIdx -lt 0) { return $null }
    foreach ($e in (Get-ObjectEntries $Text $OpenIdx)) {
        if ($e.Key -ceq $Key) { return $e }
    }
    return $null
}

# Validate the stripped (comments removed, outside strings only) text is
# still well-formed enough after our splice: balanced braces. JSONC also
# allows trailing commas; the spliced block itself never has one.
function Test-Balanced([string]$Text) {
    $depth = 0
    $i = 0
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '"') { $i = (Read-JsonString $Text $i).End; continue }
        if ($c -eq '/' -and ($i + 1) -lt $Text.Length -and ($Text[$i + 1] -eq '/' -or $Text[$i + 1] -eq '*')) {
            $i = Skip-Trivia $Text $i; continue
        }
        if ($c -eq '{' -or $c -eq '[') { $depth++ }
        elseif ($c -eq '}' -or $c -eq ']') {
            $depth--
            if ($depth -lt 0) { return $false }
        }
        $i++
    }
    return ($depth -eq 0)
}

# --------------------------------------------------------------------------
# Section 35 pull 3: post-write read-back verification. Re-scans the written
# file with the same JSONC-safe scanner and structurally checks the
# duskrouter provider block (settings.baseURL, compatibility.
# supportsPromptCacheKey at provider root, per-model context limits)
# against what was requested. Never parses keys; prints masked key only.
# --------------------------------------------------------------------------
function Test-DuskrouterReadback([string]$Text, [string]$ExpectedKeyMasked, [int]$ExpectedCtx, [string]$ExpectedBaseUrl = 'http://127.0.0.1:4141/v1', [int]$ExpectedDirectCount = 0) {
    $reasons = @()
    $ro = Skip-Trivia $Text 0
    if ($ro -ge $Text.Length -or $Text[$ro] -ne '{') { return @('root is not a JSON object') }
    if (-not (Test-Balanced $Text)) { $reasons += 'unbalanced braces' }
    $provEntry = Find-Entry $Text $ro 'providers'
    if ($null -eq $provEntry) { $provEntry = Find-Entry $Text $ro 'provider' }
    if ($null -eq $provEntry -or $Text[$provEntry.ValueStart] -ne '{') {
        return @($reasons + 'provider container missing')
    }
    $dr = Find-Entry $Text $provEntry.ValueStart 'duskrouter'
    if ($null -eq $dr -or $Text[$dr.ValueStart] -ne '{') {
        return @($reasons + 'duskrouter entry missing')
    }
    $setE = Find-Entry $Text $dr.ValueStart 'settings'
    if ($null -eq $setE -or $Text[$setE.ValueStart] -ne '{') {
        $reasons += 'settings missing'
    } else {
        $bu = Find-Entry $Text $setE.ValueStart 'baseURL'
        if ($null -eq $bu -or $Text[$bu.ValueStart] -ne '"') { $reasons += 'baseURL missing' }
        else {
            $buv = (Read-JsonString $Text $bu.ValueStart).Value
            if ($buv -cne $ExpectedBaseUrl) { $reasons += 'baseURL mismatch' }
        }
        $ak = Find-Entry $Text $setE.ValueStart 'apiKey'
        if ($null -eq $ak -or $Text[$ak.ValueStart] -ne '"') { $reasons += 'apiKey missing' }
        else {
            $akv = (Read-JsonString $Text $ak.ValueStart).Value
            if ((Format-MaskedKey $akv) -cne $ExpectedKeyMasked) { $reasons += 'apiKey mismatch (masked)' }
        }
    }
    $cmpE = Find-Entry $Text $dr.ValueStart 'compatibility'
    if ($null -eq $cmpE -or $Text[$cmpE.ValueStart] -ne '{') {
        $reasons += 'compatibility missing at provider root'
    } else {
        $spk = Find-Entry $Text $cmpE.ValueStart 'supportsPromptCacheKey'
        if ($null -eq $spk) { $reasons += 'supportsPromptCacheKey missing' }
        else {
            $vStart = $spk.ValueStart
            if ($Text.Substring($vStart, [Math]::Min(4, $Text.Length - $vStart)) -cne 'true') {
                $reasons += 'supportsPromptCacheKey not true'
            }
        }
    }
    $mdlE = Find-Entry $Text $dr.ValueStart 'models'
    if ($null -ne $mdlE -and $Text[$mdlE.ValueStart] -eq '{') {
        $directCount = @((Get-ObjectEntries $Text $mdlE.ValueStart)).Count
        if ($directCount -ne $ExpectedDirectCount) { $reasons += "direct model count mismatch ($directCount vs $ExpectedDirectCount)" }
    }
    if ($null -eq $mdlE -or $Text[$mdlE.ValueStart] -ne '{') {
        $reasons += 'models missing'
    } else {
        # No "Auto" picker entry: the default router is internal. Each
        # emitted model must carry the requested context limit.
        foreach ($child in (Get-ObjectEntries $Text $mdlE.ValueStart)) {
            $limE = Find-Entry $Text $child.ValueStart 'limit'
            if ($null -ne $limE -and $Text[$limE.ValueStart] -eq '{') {
                $ctxE = Find-Entry $Text $limE.ValueStart 'context'
                if ($null -eq $ctxE) { $reasons += ('limit.context missing for ' + $child.Key) }
                else {
                    $raw = $Text.Substring($ctxE.ValueStart, $ctxE.ValueEnd - $ctxE.ValueStart + 1)
                    if ([int]$raw -le 0 -or [int]$raw -gt $ExpectedCtx) { $reasons += ('limit.context mismatch for ' + $child.Key) }
                }
            }
        }
    }
    return $reasons
}

# --------------------------------------------------------------------------
# The provider block (plan Task 27 INTERFACE / DR7 / decisions SS14.1).
# `compatibility` is at provider root, NOT inside `settings`.
# --------------------------------------------------------------------------
function Escape-JsoncString([string]$S) {
    return ($S -replace '\\', '\\\\' -replace '"', '\"')
}

function New-DuskrouterBlock([string]$Key, [int]$Ctx, [string]$BaseUrl = 'http://127.0.0.1:4141/v1', [string]$DirectModelsJson = '') {
    $ind = '    '
    $lines = @(
        '"duskrouter": {',
        ($ind + '"name": "DuskRouter",'),
        ($ind + '"package": "@opencode/ai/providers/openai-compatible",'),
        ($ind + '"settings": {'),
        ($ind + '  "baseURL": "' + $BaseUrl + '",'),
        ($ind + '  "apiKey": "' + $Key + '",'),
        ($ind + '  "timeout": 600000'),
        ($ind + '},'),
        ($ind + '"compatibility": { "supportsPromptCacheKey": true },'),
        ($ind + '"models": {')
    )
    # Section 1.6: per-direct-id picker entries when supplied (JSON array
    # of {"id","name","context","output","reasoning"}; context capped at
    # the router cap, output defaults to 32768 when unknown).
    $directLines = @()
    if (-not [string]::IsNullOrWhiteSpace($DirectModelsJson)) {
        $entries = @($DirectModelsJson | ConvertFrom-Json)
        foreach ($e in $entries) {
            $id = [string]$e.id
            if ([string]::IsNullOrWhiteSpace($id)) { continue }
            $name = [string]$e.name
            if ([string]::IsNullOrWhiteSpace($name)) { $name = $id }
            $ctxVal = $Ctx
            if ($null -ne $e.context -and [int]$e.context -gt 0) { $ctxVal = [Math]::Min([int]$e.context, $Ctx) }
            $outVal = 32768
            if ($null -ne $e.output -and [int]$e.output -gt 0) { $outVal = [int]$e.output }
            $reasoning = 'false'
            if ($e.reasoning -eq $true) { $reasoning = 'true' }
            $directLines += ($ind + '  "' + (Escape-JsoncString $id) + '": {')
            $directLines += ($ind + '    "modelID": "' + (Escape-JsoncString $id) + '",')
            $directLines += ($ind + '    "name": "' + (Escape-JsoncString $name) + '",')
            $directLines += ($ind + '    "limit": { "context": ' + $ctxVal + ', "output": ' + $outVal + ' },')
            $directLines += ($ind + '    "capabilities": {')
            $directLines += ($ind + '      "tools": true,')
            $directLines += ($ind + '      "input": ["text", "image", "document"],')
            $directLines += ($ind + '      "output": ["text"],')
            $directLines += ($ind + '      "reasoning": { "supported": ' + $reasoning + ' }')
            $directLines += ($ind + '    }')
            $directLines += ($ind + '  }')
        }
    }
    if ($directLines.Count -gt 0) {
        for ($i = 0; $i -lt $directLines.Count; $i++) {
            $ln = $directLines[$i]
            # Entry-close lines (6-space indent + }) need a comma except the last.
            if ($ln -match '^\s{6}\}$' -and $i -lt ($directLines.Count - 1)) { $ln += ',' }
            $lines += $ln
        }
    }
    $lines += ($ind + '}')
    $lines += '}'
    return ($lines -join "`r`n")
}

# Masked copy of a block for display: the literal key never appears, and an
# already-present different sk-dkr- key in the file is masked the same way.
function Format-MaskedBlock([string]$Block, [string]$KeyToMask) {
    $masked = $Block
    if (-not [string]::IsNullOrEmpty($KeyToMask)) {
        $masked = $masked.Replace($KeyToMask, (Format-MaskedKey $KeyToMask))
    }
    return $masked
}

function Write-Preview {
    param([string]$NewBlock, [string]$EffectiveKey, [string]$ExistingTextMasked)
    Write-Host '--- DuskRouter provider block (preview; key masked) ---'
    $shown = Format-MaskedBlock $NewBlock $EffectiveKey
    Write-Host $shown
    Write-Host '--- end preview ---'
    if (-not [string]::IsNullOrEmpty($ExistingTextMasked)) {
        Write-Host $ExistingTextMasked
    }
}

# --------------------------------------------------------------------------
# key precedence: -ApiKey > env > secure prompt
# --------------------------------------------------------------------------
$key = $null
if (-not [string]::IsNullOrWhiteSpace($ApiKey)) {
    $key = $ApiKey
}
elseif (-not [string]::IsNullOrWhiteSpace($env:DUSKROUTER_API_KEY)) {
    $key = $env:DUSKROUTER_API_KEY
}
else {
    $secure = Read-Host 'DuskRouter client key (sk-dkr-...)' -AsSecureString
    $key = ConvertTo-SecurePlain $secure
    if ($null -ne $secure) { $secure.Dispose() }
}
if ([string]::IsNullOrWhiteSpace($key)) {
    throw 'No DuskRouter API key supplied (-ApiKey, $env:DUSKROUTER_API_KEY, or prompt). Config untouched.'
}
$maskedKey = Format-MaskedKey $key

# --------------------------------------------------------------------------
if (-not (Test-Path -LiteralPath $ConfigPath)) {
    throw "Config not found: $ConfigPath (config untouched)"
}

$bytes = [System.IO.File]::ReadAllBytes($ConfigPath)
$hasBom = ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF)
$off = 0
if ($hasBom) { $off = 3 }
$text = [System.Text.Encoding]::UTF8.GetString($bytes, $off, $bytes.Length - $off)
$nl = "`r`n"
if ($text.Contains("`n") -and -not $text.Contains("`r`n")) { $nl = "`n" }

$rootOpen = Skip-Trivia $text 0
if ($rootOpen -ge $text.Length -or $text[$rootOpen] -ne '{') {
    throw "Config does not start with a JSON object; aborting without changes: $ConfigPath"
}
if (-not (Test-Balanced $text)) {
    throw "Config has unbalanced braces; aborting without changes: $ConfigPath"
}

# container choice: existing `providers` wins; else existing singular
# `provider`; else create `providers`. Never create both.
$providersEntry = Find-Entry $text $rootOpen 'providers'
$providerEntry  = Find-Entry $text $rootOpen 'provider'
$containerName  = $null
$containerEntry = $null
if ($null -ne $providersEntry) { $containerName = 'providers'; $containerEntry = $providersEntry }
elseif ($null -ne $providerEntry) { $containerName = 'provider'; $containerEntry = $providerEntry }

$newBlock = New-DuskrouterBlock $key $ContextLimit $BaseUrl $DirectModelsJson

# existing key (for the masked no-op message only; value never printed)
$existingKeyNote = $null
if ($null -ne $containerEntry) {
    $cvs = $containerEntry.ValueStart
    if ($cvs -lt $text.Length -and $text[$cvs] -eq '{') {
        $drEntry = Find-Entry $text $cvs 'duskrouter'
        if ($null -ne $drEntry -and $text[$drEntry.ValueStart] -eq '{') {
            $settingsEntry = Find-Entry $text $drEntry.ValueStart 'settings'
            if ($null -ne $settingsEntry -and $text[$settingsEntry.ValueStart] -eq '{') {
                $apiEntry = Find-Entry $text $settingsEntry.ValueStart 'apiKey'
                if ($null -ne $apiEntry -and $text[$apiEntry.ValueStart] -eq '"') {
                    $existingVal = (Read-JsonString $text $apiEntry.ValueStart).Value
                    if (-not [string]::IsNullOrEmpty($existingVal)) {
                        $existingKeyNote = "Existing duskrouter apiKey in file: $(Format-MaskedKey $existingVal)"
                    }
                    $existingBlock = $text.Substring($drEntry.KeyStart, ($drEntry.ValueEnd - $drEntry.KeyStart + 1))
                    if ($existingBlock -ceq ('"duskrouter": ' + $newBlock) -or $existingBlock -ceq $newBlock) {
                        Write-Host 'DuskRouter provider already up to date; no changes made.'
                        return
                    }
                }
            }
        }
    }
}

# ---------------- build spliced text (outside the block: byte-identical)
$newText = $null
if ($null -ne $containerEntry) {
    $cvs = $containerEntry.ValueStart
    if ($cvs -ge $text.Length -or $text[$cvs] -ne '{') {
        throw "Top-level '$containerName' is not an object; aborting without changes: $ConfigPath"
    }
    $drEntry = Find-Entry $text $cvs 'duskrouter'
    if ($null -ne $drEntry) {
        # replace the whole existing entry text in place
        $newText = $text.Substring(0, $drEntry.KeyStart) + $newBlock + $text.Substring($drEntry.ValueEnd + 1)
    }
    else {
        # insert as first entry of the container object
        $insertAt = $cvs + 1
        $afterOpen = Skip-Trivia $text $insertAt
        $isEmpty = ($afterOpen -lt $text.Length -and $text[$afterOpen] -eq '}')
        if ($isEmpty) {
            $newText = $text.Substring(0, $insertAt) + $nl + '    ' + $newBlock + $nl + $text.Substring($insertAt)
        }
        else {
            $newText = $text.Substring(0, $insertAt) + $nl + '    ' + $newBlock + ',' + $text.Substring($insertAt)
        }
    }
}
else {
    # create the `providers` container as the first top-level entry
    $insertAt = $rootOpen + 1
    $afterOpen = Skip-Trivia $text $insertAt
    $isEmpty = ($afterOpen -lt $text.Length -and $text[$afterOpen] -eq '}')
    $containerText = '"providers": {' + $nl + '    ' + $newBlock + $nl + '  }'
    if ($isEmpty) {
        $newText = $text.Substring(0, $insertAt) + $nl + '  ' + $containerText + $nl + $text.Substring($insertAt)
    }
    else {
        $newText = $text.Substring(0, $insertAt) + $nl + '  ' + $containerText + ',' + $text.Substring($insertAt)
    }
}

if (-not (Test-Balanced $newText)) {
    throw 'Internal error: spliced config is unbalanced; aborting without writing.'
}

# ---------------- preview / apply
$wantWrite = $Apply

if ($PSCmdlet.ShouldProcess($ConfigPath, 'install/update DuskRouter provider')) {
    if (-not $wantWrite) {
        Write-Preview $newBlock $key $existingKeyNote
        Write-Host "Dry run (no -Apply): key $(Format-MaskedKey $key) would be written to container '$containerName' in $ConfigPath. Nothing was written. Re-run with -Apply to commit."
        return
    }

    Write-Preview $newBlock $key $existingKeyNote

    # America/New_York backup timestamp (.NET 5.1 has no TimeZoneInfo conveniences beyond GetTimeZone; convert via UTC offset rules)
    $tz = [TimeZoneInfo]::FindSystemTimeZoneById('Eastern Standard Time')
    $nowNy = [TimeZoneInfo]::ConvertTimeFromUtc([DateTime]::UtcNow, $tz)
    $stamp = $nowNy.ToString('yyyyMMdd-HHmmss', [System.Globalization.CultureInfo]::InvariantCulture)
    $backupPath = $ConfigPath + '.bak-duskrouter-' + $stamp
    if (Test-Path -LiteralPath $backupPath) {
        $backupPath = $backupPath + '-' + (Get-UnixTimeSeconds)
    }
    Copy-Item -LiteralPath $ConfigPath -Destination $backupPath -Force
    Write-Host "Backup created: $backupPath"

    $enc = New-Object System.Text.UTF8Encoding($hasBom)
    [System.IO.File]::WriteAllText($ConfigPath, $newText, $enc)
    # Section 35 pull 3: post-write read-back. On any mismatch or parse
    # failure restore the timestamped backup and exit non-zero, plainly.
    $readbackProblems = @()
    try {
        $rbBytes = [System.IO.File]::ReadAllBytes($ConfigPath)
        $rbOff = 0
        if ($rbBytes.Length -ge 3 -and $rbBytes[0] -eq 0xEF -and $rbBytes[1] -eq 0xBB -and $rbBytes[2] -eq 0xBF) { $rbOff = 3 }
        $rbText = [System.Text.Encoding]::UTF8.GetString($rbBytes, $rbOff, $rbBytes.Length - $rbOff)
        $expectedDirect = 0
if (-not [string]::IsNullOrWhiteSpace($DirectModelsJson)) { $expectedDirect = @($DirectModelsJson | ConvertFrom-Json).Count }
$readbackProblems = @(Test-DuskrouterReadback $rbText (Format-MaskedKey $key) $ContextLimit $BaseUrl $expectedDirect)
    } catch {
        $readbackProblems = @('read-back threw: ' + $_.Exception.Message)
    }
    if ($readbackProblems.Count -gt 0) {
        Copy-Item -LiteralPath $backupPath -Destination $ConfigPath -Force
        throw ("Post-write read-back verification FAILED (" + ($readbackProblems -join '; ') + "). Backup restored from $backupPath; config left as it was. Nothing else changed.")
    }
    Write-Host "Read-back verification OK (duskrouter block structurally matches requested)."
    Write-Host "DuskRouter provider written to container '$containerName' in $ConfigPath (key $(Format-MaskedKey $key))."
}
else {
    # -WhatIf: ShouldProcess returned $false; nothing is written.
    Write-Preview $newBlock $key $existingKeyNote
    Write-Host "What if: DuskRouter provider would be written to container '$containerName' in $ConfigPath (key $(Format-MaskedKey $key)). Nothing was written (-WhatIf)."
    return
}
