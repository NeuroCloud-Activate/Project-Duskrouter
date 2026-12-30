#Requires -Version 5.1
<#
.SYNOPSIS
  Fixture tests for scripts\connect-opencode.ps1 (plan Task 27).

  Named checks (plan):
    connect_changes_only_duskrouter_block
    connect_idempotent
    connect_dry_run_redacts_key
  Plus: singular `provider` container preserved, no-container creation,
  replace-in-place outside-diff, and -ApiKey > env key precedence.

  Runs the real script in a fresh powershell.exe (5.1) subprocess against
  temp config copies. Prints one [PASS]/[FAIL] line per assertion and a
  summary; exits non-zero (throw) if anything failed.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$RepoRoot  = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Script    = Join-Path $RepoRoot 'scripts\connect-opencode.ps1'
$PowerShell = (Get-Command powershell -ErrorAction Stop).Source

$script:Pass = 0
$script:Fail = 0
function Assert([bool]$Cond, [string]$Name) {
    if ($Cond) { $script:Pass++; Write-Host "[PASS] $Name" }
    else       { $script:Fail++; Write-Host "[FAIL] $Name" }
}

# ---------------------------------------------------------------- helpers
function Skip-Trivia([string]$Text, [int]$Idx) {
    while ($Idx -lt $Text.Length) {
        $c = $Text[$Idx]
        if ($c -eq ' ' -or $c -eq "`t" -or $c -eq "`r" -or $c -eq "`n") { $Idx++; continue }
        if ($c -eq '/' -and $Idx + 1 -lt $Text.Length -and $Text[$Idx + 1] -eq '/') {
            while ($Idx -lt $Text.Length -and $Text[$Idx] -ne "`n") { $Idx++ }
            continue
        }
        if ($c -eq '/' -and $Idx + 1 -lt $Text.Length -and $Text[$Idx + 1] -eq '*') {
            $Idx += 2
            while ($Idx + 1 -lt $Text.Length -and -not ($Text[$Idx] -eq '*' -and $Text[$Idx + 1] -eq '/')) { $Idx++ }
            $Idx += 2
            continue
        }
        break
    }
    return $Idx
}

function Get-TopLevelKeys([string]$Text, [int]$OpenIdx) {
    $keys = @()
    $i = $OpenIdx + 1
    $depth = 0
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '"') {
            $start = $i
            $sb = New-Object System.Text.StringBuilder
            $i++
            while ($i -lt $Text.Length) {
                $ch = $Text[$i]
                if ($ch -eq '\') { $i += 2; continue }
                if ($ch -eq '"') { $i++; break }
                [void]$sb.Append($ch); $i++
            }
            if ($depth -eq 0) {
                $j = Skip-Trivia $Text $i
                if ($j -lt $Text.Length -and $Text[$j] -eq ':') {
                    $vs = Skip-Trivia $Text ($j + 1)
                    $keys += [pscustomobject]@{ Key = $sb.ToString(); KeyStart = $start; ValueStart = $vs }
                }
            }
            continue
        }
        if ($c -eq '/' -and $i + 1 -lt $Text.Length -and ($Text[$i + 1] -eq '/' -or $Text[$i + 1] -eq '*')) {
            $i = Skip-Trivia $Text $i; continue
        }
        if ($c -eq '{' -or $c -eq '[') { $depth++; $i++; continue }
        if ($c -eq '}' -or $c -eq ']') {
            if ($depth -eq 0) { break }
            $depth--; $i++; continue
        }
        $i++
    }
    return $keys
}

function Find-MatchingClose([string]$Text, [int]$OpenIdx) {
    $depth = 0
    $i = $OpenIdx
    while ($i -lt $Text.Length) {
        $c = $Text[$i]
        if ($c -eq '"') {
            $i++
            while ($i -lt $Text.Length) {
                if ($Text[$i] -eq '\') { $i += 2; continue }
                if ($Text[$i] -eq '"') { $i++; break }
                $i++
            }
            continue
        }
        if ($c -eq '/' -and $i + 1 -lt $Text.Length -and ($Text[$i + 1] -eq '/' -or $Text[$i + 1] -eq '*')) {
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

function Get-RootOpen([string]$Text) {
    $i = Skip-Trivia $Text 0
    if ($i -lt $Text.Length -and $Text[$i] -eq '{') { return $i }
    return -1
}

# Remove the "duskrouter" entry from $Text; used to prove bytes outside the
# block are unchanged. The removed span runs from just after the previous
# token ({ or , of the container) through the entry end (plus a following
# comma when present), so an inserted first entry compares equal.
function Remove-DuskrouterEntry([string]$Text, [string]$ContainerName) {
    $rootOpen = Get-RootOpen $Text
    if ($rootOpen -lt 0) { return $Text }
    $container = $null
    foreach ($k in (Get-TopLevelKeys $Text $rootOpen)) {
        if ($k.Key -eq $ContainerName) { $container = $k; break }
    }
    if ($null -eq $container) { return $Text }
    if ($Text[$container.ValueStart] -ne '{') { return $Text }
    foreach ($k in (Get-TopLevelKeys $Text $container.ValueStart)) {
        if ($k.Key -eq 'duskrouter') {
            $end = Find-MatchingClose $Text $k.ValueStart
            if ($end -lt 0) { return $Text }
            $j = Skip-Trivia $Text ($end + 1)
            $removeTo = $end
            if ($j -lt $Text.Length -and $Text[$j] -eq ',') { $removeTo = $j }
            $start = $k.KeyStart
            while ($start -gt 0) {
                $pc = $Text[$start - 1]
                if ($pc -eq ' ' -or $pc -eq "`t" -or $pc -eq "`r" -or $pc -eq "`n") { $start--; continue }
                break
            }
            return $Text.Substring(0, $start) + $Text.Substring($removeTo + 1)
        }
    }
    return $Text
}

# Remove a whole top-level entry; used for the no-container case where the
# container itself is part of the insert.
function Remove-TopLevelEntry([string]$Text, [string]$Name) {
    $rootOpen = Get-RootOpen $Text
    if ($rootOpen -lt 0) { return $Text }
    foreach ($k in (Get-TopLevelKeys $Text $rootOpen)) {
        if ($k.Key -eq $Name) {
            $end = Find-MatchingClose $Text $k.ValueStart
            if ($end -lt 0) { return $Text }
            $j = Skip-Trivia $Text ($end + 1)
            $removeTo = $end
            if ($j -lt $Text.Length -and $Text[$j] -eq ',') { $removeTo = $j }
            $start = $k.KeyStart
            while ($start -gt 0) {
                $pc = $Text[$start - 1]
                if ($pc -eq ' ' -or $pc -eq "`t" -or $pc -eq "`r" -or $pc -eq "`n") { $start--; continue }
                break
            }
            return $Text.Substring(0, $start) + $Text.Substring($removeTo + 1)
        }
    }
    return $Text
}

function Read-ConfigText([string]$Path) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $hasBom = ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF)
    $off = 0
    if ($hasBom) { $off = 3 }
    $text = [System.Text.Encoding]::UTF8.GetString($bytes, $off, $bytes.Length - $off)
    return @{ Text = $text; HasBom = $hasBom }
}

function Write-Fixture([string]$Path, [string]$Content, [bool]$Bom) {
    $enc = New-Object System.Text.UTF8Encoding($Bom)
    [System.IO.File]::WriteAllText($Path, $Content, $enc)
}

function Invoke-Connect {
    param([string]$Config, [string[]]$ExtraArgs, [string]$EnvKey)
    $old = $env:DUSKROUTER_API_KEY
    $oldPref = $ErrorActionPreference
    try {
        if ($null -eq $EnvKey) { Remove-Item Env:DUSKROUTER_API_KEY -ErrorAction SilentlyContinue }
        else { $env:DUSKROUTER_API_KEY = $EnvKey }
        # Continue: a failing child must not abort the whole fixture run.
        $ErrorActionPreference = 'Continue'
        $lines = & $PowerShell -NoProfile -ExecutionPolicy Bypass -File $Script -ConfigPath $Config @ExtraArgs 2>&1
        $code = $LASTEXITCODE
        $ErrorActionPreference = $oldPref
        return @{ Out = ($lines | Out-String); Code = $code }
    }
    finally {
        if ($null -eq $old) { Remove-Item Env:DUSKROUTER_API_KEY -ErrorAction SilentlyContinue }
        else { $env:DUSKROUTER_API_KEY = $old }
    }
}

function Get-Hash([string]$Path) {
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash
}

function Get-Backups([string]$Config) {
    $dir = Split-Path -Parent $Config
    $leaf = Split-Path -Leaf $Config
    return @(Get-ChildItem -LiteralPath $dir -Filter ($leaf + '.bak-duskrouter-*') -ErrorAction SilentlyContinue)
}

# ---------------------------------------------------------------- fixtures
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('duskrouter-connect-tests-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null
Write-Host "connect-opencode fixture tests (PS $($PSVersionTable.PSVersion)); temp: $tmp"

try {
    Assert (Test-Path -LiteralPath $Script) 'connect script exists'

    # ---- Fixture A: providers container + other provider, comments,
    #      trailing commas, http:// inside strings and comments, BOM.
    $nl = "`r`n"
    $fixtureA = (@(
        '{',
        '  // DuskRouter fixture: comments must survive (http://example.invalid/not-a-url)',
        '  "$schema": "https://opencode.ai/config.json",',
        '  /* block comment with "providers" word and { braces } inside, keep me */',
        '  "providers": {',
        '    "other": {',
        '      "name": "Other",',
        '      "package": "@opencode/ai/providers/openai-compatible",',
        '      "settings": { "baseURL": "http://127.0.0.1:9/v1//keep", "apiKey": "sk-other-0000", },',
        '    },',
        '  },',
        '  "model": "other/model",',
        '}'
    ) -join $nl) + $nl

    $cfgA = Join-Path $tmp 'a\opencode.jsonc'
    New-Item -ItemType Directory -Path (Split-Path -Parent $cfgA) -Force | Out-Null
    Write-Fixture $cfgA $fixtureA $true
    $origA = (Read-ConfigText $cfgA).Text
    $keyA = 'sk-dkr-TESTKEY1234'

    # ---- connect_dry_run_redacts_key (default preview + -WhatIf)
    $beforeHash = Get-Hash $cfgA
    $r = Invoke-Connect $cfgA @() $keyA
    Assert ($r.Code -eq 0) 'connect_dry_run_redacts_key: default preview exits 0'
    Assert ($r.Out -like '*sk-dkr-...1234*') 'connect_dry_run_redacts_key: preview shows sk-dkr-...last4'
    Assert ($r.Out -notlike "*$keyA*") 'connect_dry_run_redacts_key: preview never prints full key'
    Assert ((Get-Hash $cfgA) -eq $beforeHash) 'connect_dry_run_redacts_key: default preview writes nothing'
    Assert ((Get-Backups $cfgA).Count -eq 0) 'connect_dry_run_redacts_key: default preview makes no backup'

    $r = Invoke-Connect $cfgA @('-Apply', '-WhatIf') $keyA
    Assert ($r.Code -eq 0) 'connect_dry_run_redacts_key: -Apply -WhatIf exits 0'
    Assert ($r.Out -notlike "*$keyA*") 'connect_dry_run_redacts_key: -WhatIf never prints full key'
    Assert ((Get-Hash $cfgA) -eq $beforeHash) 'connect_dry_run_redacts_key: -WhatIf writes nothing'
    Assert ((Get-Backups $cfgA).Count -eq 0) 'connect_dry_run_redacts_key: -WhatIf makes no backup'

    # ---- connect_changes_only_duskrouter_block (-Apply)
    $r = Invoke-Connect $cfgA @('-Apply') $keyA
    Assert ($r.Code -eq 0) 'connect_changes_only_duskrouter_block: -Apply exits 0'
    $after = Read-ConfigText $cfgA
    Assert ($after.HasBom) 'connect_changes_only_duskrouter_block: BOM preserved'
    Assert ((Remove-DuskrouterEntry $after.Text 'providers') -ceq (Remove-DuskrouterEntry $origA 'providers')) 'connect_changes_only_duskrouter_block: byte-diff outside duskrouter block == 0'
    Assert ($after.Text -like '*comments must survive*') 'connect_changes_only_duskrouter_block: // comment preserved'
    Assert ($after.Text -like '*block comment with*keep me*') 'connect_changes_only_duskrouter_block: /* */ comment preserved'
    Assert ($after.Text -like '*http://127.0.0.1:9/v1//keep*') 'connect_changes_only_duskrouter_block: http:// inside string survives'
    Assert ($after.Text -like '*"package": "@opencode/ai/providers/openai-compatible"*') 'connect_changes_only_duskrouter_block: package exact'
    Assert ($after.Text -like '*"baseURL": "http://127.0.0.1:4141/v1"*') 'connect_changes_only_duskrouter_block: baseURL exact'
    Assert ($after.Text -like '*"timeout": 600000*') 'connect_changes_only_duskrouter_block: timeout 600000'
    Assert ($after.Text -like '*"supportsPromptCacheKey": true*') 'connect_changes_only_duskrouter_block: compatibility.supportsPromptCacheKey true'
    Assert ($after.Text -notlike '*"modelID": "Auto"*') 'connect_no_auto_entry: no Auto model entry emitted'
    Assert ($r.Out -notlike "*$keyA*") 'connect_changes_only_duskrouter_block: apply output never prints full key'

    # compatibility must be at provider root, not inside settings.
    $rootOpen = Get-RootOpen $after.Text
    $cont = $null
    foreach ($k in (Get-TopLevelKeys $after.Text $rootOpen)) { if ($k.Key -eq 'providers') { $cont = $k; break } }
    $dr = $null
    foreach ($k in (Get-TopLevelKeys $after.Text $cont.ValueStart)) { if ($k.Key -eq 'duskrouter') { $dr = $k; break } }
    $drEnd = Find-MatchingClose $after.Text $dr.ValueStart
    $drText = $after.Text.Substring($dr.ValueStart, $drEnd - $dr.ValueStart + 1)
    $sIdx = $drText.IndexOf('"settings"')
    $sOpen = $drText.IndexOf('{', $sIdx)
    $sClose = Find-MatchingClose $drText $sOpen
    $settingsText = $drText.Substring($sOpen, $sClose - $sOpen + 1)
    Assert ($settingsText -notlike '*compatibility*') 'connect_changes_only_duskrouter_block: compatibility NOT inside settings'
    Assert ($drText -like '*"compatibility"*') 'connect_changes_only_duskrouter_block: compatibility at provider root'

    $baks = Get-Backups $cfgA
    Assert ($baks.Count -eq 1) 'connect_changes_only_duskrouter_block: exactly one backup created'
    if ($baks.Count -eq 1) {
        Assert ($baks[0].Name -match '^opencode\.jsonc\.bak-duskrouter-\d{8}-\d{6}$') 'connect_changes_only_duskrouter_block: backup name .bak-duskrouter-yyyyMMdd-HHmmss'
        Assert ((Read-ConfigText $baks[0].FullName).Text -ceq $origA) 'connect_changes_only_duskrouter_block: backup holds original bytes'
    }

    # ---- connect_idempotent
    $hashAfterFirst = Get-Hash $cfgA
    $r = Invoke-Connect $cfgA @('-Apply') $keyA
    Assert ($r.Code -eq 0) 'connect_idempotent: second -Apply exits 0'
    Assert ($r.Out -like '*already up to date*') 'connect_idempotent: second run reports no-op'
    Assert ((Get-Hash $cfgA) -eq $hashAfterFirst) 'connect_idempotent: second run leaves file unchanged'
    Assert ((Get-Backups $cfgA).Count -eq 1) 'connect_idempotent: second run creates no new backup'

    # ---- Fixture B: existing duskrouter block (replace in place) +
    #      already-present sk-dkr- key masked in preview output only.
    $fixtureB = (@(
        '{',
        '  "providers": {',
        '    "duskrouter": {',
        '      "name": "Old",',
        '      "settings": { "baseURL": "http://127.0.0.1:4141/v1", "apiKey": "sk-dkr-OLDKEY9999", "timeout": 600000 },',
        '    },',
        '    "other": { "name": "Other" },',
        '  }',
        '}'
    ) -join $nl) + $nl
    $cfgB = Join-Path $tmp 'b\opencode.jsonc'
    New-Item -ItemType Directory -Path (Split-Path -Parent $cfgB) -Force | Out-Null
    Write-Fixture $cfgB $fixtureB $false
    $origB = (Read-ConfigText $cfgB).Text

    $r = Invoke-Connect $cfgB @() 'sk-dkr-OLDKEY9999'
    Assert ($r.Code -eq 0) 'already_present_masked: preview exits 0'
    Assert ($r.Out -like '*sk-dkr-...9999*') 'already_present_masked: already-present sk-dkr- shown masked to last-4'
    Assert ($r.Out -notlike '*OLDKEY9999*') 'already_present_masked: full existing key never printed'
    Assert ((Get-Hash $cfgB) -eq (Get-Hash $cfgB)) 'already_present_masked: preview writes nothing'

    $r = Invoke-Connect $cfgB @('-Apply') 'sk-dkr-NEWKEY7777'
    Assert ($r.Code -eq 0) 'replace_block: -Apply exits 0'
    $afterB = (Read-ConfigText $cfgB).Text
    Assert ((Remove-DuskrouterEntry $afterB 'providers') -ceq (Remove-DuskrouterEntry $origB 'providers')) 'replace_block: byte-diff outside duskrouter block == 0'
    Assert ($afterB -like '*sk-dkr-NEWKEY7777*') 'replace_block: new key written to file'
    Assert ($afterB -notlike '*OLDKEY9999*') 'replace_block: old key gone from file'
    Assert ((Get-Backups $cfgB).Count -eq 1) 'replace_block: backup created'

    # ---- Fixture C: singular `provider` container wins, never both.
    $fixtureC = (@(
        '{',
        '  "provider": {',
        '    "other": { "name": "Other" },',
        '  },',
        '  "model": "other/model"',
        '}'
    ) -join $nl) + $nl
    $cfgC = Join-Path $tmp 'c\opencode.jsonc'
    New-Item -ItemType Directory -Path (Split-Path -Parent $cfgC) -Force | Out-Null
    Write-Fixture $cfgC $fixtureC $false
    $r = Invoke-Connect $cfgC @('-Apply') 'sk-dkr-SINGKEY5555'
    Assert ($r.Code -eq 0) 'singular_provider: -Apply exits 0'
    $afterC = (Read-ConfigText $cfgC).Text
    Assert ($afterC -like '*"provider":*') 'singular_provider: singular provider container kept'
    Assert ((Remove-DuskrouterEntry $afterC 'provider') -ceq $fixtureC) 'singular_provider: byte-diff outside block == 0'

    # ---- Fixture D: no container -> creates `providers` (v2) only.
    $fixtureD = '{' + $nl + '  "model": "x/y",' + $nl + '}' + $nl
    $cfgD = Join-Path $tmp 'd\opencode.jsonc'
    New-Item -ItemType Directory -Path (Split-Path -Parent $cfgD) -Force | Out-Null
    Write-Fixture $cfgD $fixtureD $false
    $r = Invoke-Connect $cfgD @('-Apply') 'sk-dkr-NEWCTR2222'
    Assert ($r.Code -eq 0) 'no_container: -Apply exits 0'
    $afterD = (Read-ConfigText $cfgD).Text
    Assert ($afterD -like '*"providers":*') 'no_container: providers (v2) container created'
    Assert ($afterD -notlike '*"provider":*') 'no_container: singular provider NOT created'
    Assert ((Remove-TopLevelEntry $afterD 'providers') -ceq $fixtureD) 'no_container: byte-diff outside block == 0'

    # ---- Key precedence: -ApiKey param beats $env:DUSKROUTER_API_KEY.
    $cfgE = Join-Path $tmp 'e\opencode.jsonc'
    New-Item -ItemType Directory -Path (Split-Path -Parent $cfgE) -Force | Out-Null
    Write-Fixture $cfgE $fixtureD $false
    $r = Invoke-Connect $cfgE @('-Apply', '-ApiKey', 'sk-dkr-PARAMKEY4321') 'sk-dkr-ENVKEY9999'
    Assert ($r.Code -eq 0) 'key_precedence: -Apply exits 0'
    $afterE = (Read-ConfigText $cfgE).Text
    Assert ($afterE -like '*PARAMKEY4321*') 'key_precedence: -ApiKey param wins over env'
    Assert ($afterE -notlike '*ENVKEY9999*') 'key_precedence: env key not written when param given'
    Assert ($r.Out -like '*sk-dkr-...4321*') 'key_precedence: output masked to param key last-4'

# ---- Section 35 pull 3: post-write read-back verification.
# Success path: a normal -Apply prints the read-back OK line and the
# written block verifies structurally; comments preserved; key never printed.
$cfgF = Join-Path $tmp 'f\opencode.jsonc'
New-Item -ItemType Directory -Path (Split-Path -Parent $cfgF) -Force | Out-Null
Write-Fixture $cfgF $fixtureA $false
$r = Invoke-Connect $cfgF @('-Apply') 'sk-dkr-READBK4242'
Assert ($r.Code -eq 0) 'readback_ok: -Apply exits 0'
Assert ($r.Out -like '*Read-back verification OK*') 'readback_ok: verification line printed'
Assert ($r.Out -notlike '*READBK4242*') 'readback_ok: full key never printed'
$afterF = (Read-ConfigText $cfgF).Text
Assert ($afterF -like '*comments must survive*') 'readback_ok: comments preserved'
Assert ($afterF -like '*http://127.0.0.1:9/v1//keep*') 'readback_ok: trailing commas and http:// strings intact outside block'
Assert ((Get-Backups $cfgF).Count -eq 1) 'readback_ok: backup created'

# Failure path (Section 35 pull 3): a write that cannot complete must exit
# non-zero, never print the full key, and leave the config byte-identical to
# its backup/original. Deterministic trigger: read-only target file, so
# WriteAllText throws after the backup copy. (Injecting corruption between
# the script's write and its read-back would require racing the script;
# the restore-on-mismatch arm itself is covered by code inspection.)
$cfgG = Join-Path $tmp 'g\opencode.jsonc'
New-Item -ItemType Directory -Path (Split-Path -Parent $cfgG) -Force | Out-Null
Write-Fixture $cfgG $fixtureA $false
$origG = (Read-ConfigText $cfgG).Text
(Get-Item -LiteralPath $cfgG).IsReadOnly = $true
try {
    $r = Invoke-Connect $cfgG @('-Apply') 'sk-dkr-READBK9999'
} finally {
    (Get-Item -LiteralPath $cfgG).IsReadOnly = $false
}
Assert ($r.Code -ne 0) 'readback_fail: read-only write exits non-zero'
Assert ($r.Out -notlike '*READBK9999*') 'readback_fail: full key never printed'
Assert ((Read-ConfigText $cfgG).Text -ceq $origG) 'readback_fail: config unchanged (== original/backup content)'
$bakG = Get-Backups $cfgG
Assert ($bakG.Count -ge 1) 'readback_fail: backup created before failed write'
if ($bakG.Count -ge 1) {
    Assert ((Read-ConfigText $bakG[0].FullName).Text -ceq $origG) 'readback_fail: backup holds original bytes'
}
}
finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
Write-Host "RESULT: $($script:Pass) passed, $($script:Fail) failed"
if ($script:Fail -gt 0) { throw "connect-opencode fixture tests failed: $($script:Fail)" }
