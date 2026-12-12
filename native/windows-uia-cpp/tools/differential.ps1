#Requires -Version 5.1
# Differential contract check of two helper builds (for example the retired
# C++ helper against the Rust helper). The same JSONL request sequences,
# including malformed, oversized, unknown-field and wrong-tier requests, run
# against the WinForms fixture in background-semantic mode only; opaque ids
# (t-/s-/e- handles) are renumbered by first appearance before comparison.
#
# Safe on a live desktop: only UIA patterns are used. No physical input, no
# visual capture (--visual-enabled), no lifecycle (--lifecycle-enabled) and no
# interactive tier are exercised.
#
#   powershell -ExecutionPolicy Bypass -File tools\differential.ps1 `
#     -Reference <old adl-windows-uia-helper.exe> -Candidate <new adl-windows-uia-helper.exe>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Reference,
    [Parameter(Mandatory)][string]$Candidate,
    [string]$Fixture = "",
    [string]$LogDir = ""
)
$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrEmpty($Fixture)) { $Fixture = Join-Path $root "tools\fixture\bin\Release\net8.0-windows\win-x64\FixtureApp.exe" }
if (-not (Test-Path $Fixture)) { throw "fixture not found: $Fixture (dotnet build tools\fixture\FixtureApp.csproj -c Release)" }
if ([string]::IsNullOrEmpty($LogDir)) { $LogDir = Join-Path ([IO.Path]::GetTempPath()) "adl-differential" }
New-Item -ItemType Directory -Force $LogDir | Out-Null
$controls = Join-Path $root "controls.example.json"
$findExe = Join-Path $env:WINDIR "System32\find.exe"

function Start-Helper([string]$exe, [string]$arguments) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $psi.Arguments = $arguments
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = [Text.Encoding]::UTF8
    return [System.Diagnostics.Process]::Start($psi)
}

# Opaque handles differ per run; renumber them by first appearance.
function Normalize([string]$text, [hashtable]$map) {
    $text = [regex]::Replace($text, '"x":-?\d+,"y":-?\d+', '"x":X,"y":Y')
    return [regex]::Replace($text, '\b([tse])-[0-9a-f]{32}\b', {
        param($m)
        $key = $m.Value
        if (-not $map.ContainsKey($key)) { $map[$key] = "<$($m.Groups[1].Value)$($map.Count + 1)>" }
        return $map[$key]
    })
}

# One request/response exchange; a null request line is sent as an empty line.
function Exchange($state, [string]$line, [switch]$NoReply) {
    $state.p.StandardInput.WriteLine($line)
    $state.p.StandardInput.Flush()
    if ($NoReply) { return $null }
    $read = $state.p.StandardOutput.ReadLineAsync()
    if (-not $read.Wait(20000)) { $state.p.Kill(); throw "helper response deadline exceeded for: $($line.Substring(0, [Math]::Min(80, $line.Length)))" }
    $reply = $read.Result
    if ($null -eq $reply) { $reply = "<EOF>" }
    $requestText = Normalize $line $state.map
    $state.log.Add("REQ " + $requestText.Substring(0, [Math]::Min(200, $requestText.Length))) | Out-Null
    $state.log.Add("RES " + (Normalize $reply $state.map)) | Out-Null
    if ($reply -eq "<EOF>") { return $null }
    try { return ($reply | ConvertFrom-Json) } catch { return $null }
}

function J($table) { return ($table | ConvertTo-Json -Compress -Depth 8) }

function Run-Sequence([string]$exe, [string]$extra) {
    $fx = Start-Process -FilePath $Fixture -PassThru
    for ($wait = 0; $wait -lt 60; $wait++) { Start-Sleep -Milliseconds 500; $fx.Refresh(); if ($fx.MainWindowHandle -ne 0) { break } }
    Start-Sleep -Seconds 1
    $state = @{ log = New-Object System.Collections.ArrayList; map = @{}; p = $null; n = 0; ids = @{}; rev = 0; target = ""; sid = "" }
    try {
        $state.p = Start-Helper $exe "--app-id fixture --app-path `"$Fixture`" $extra"
        function Rq($table) { $state.n++; $table["request_id"] = "r$($state.n)"; return Exchange $state (J $table) }
        $d = Rq @{ op = "discover" }
        $target = $d.result.targets[0].target_id
        $state.target = $target
        Rq @{ op = "discover"; input_token = "x" } | Out-Null
        Exchange $state "{" | Out-Null
        Exchange $state "[]" | Out-Null
        Exchange $state '{"op":5,"request_id":0,"pid":8}' | Out-Null
        Exchange $state '{"op":5,"request_id":0}' | Out-Null
        Exchange $state '{"op":5,"request_id":"r"}' | Out-Null
        Exchange $state '{"op":"open\u0000","request_id":"r"}' | Out-Null
        Exchange $state '{"op":"Open","request_id":"r"}' | Out-Null
        Exchange $state '{"op":"cancel_input","request_id":"r"}' -NoReply | Out-Null
        Exchange $state '{"op":"discover","request_id":"r","op":"snapshot","target_id":"x","session_id":"y"}' | Out-Null
        Exchange $state ('{"op":"discover","request_id":"r","pad":"' + ('a' * 70000) + '"}') | Out-Null
        Exchange $state ('{"op":"discover","request_id":"' + ('i' * 129) + '"}') | Out-Null
        Exchange $state '{"op":"discover","request_id":"r","allow_all":true}' | Out-Null
        Exchange $state '{"op":"application","request_id":"r","action":"status"}' | Out-Null
        Exchange $state '{"op":"application","request_id":"r","action":"quit","pid":1}' | Out-Null
        Exchange $state '{"op":"application","request_id":"r","action":"bogus"}' | Out-Null
        Rq @{ op = "open"; mode = "strict_isolated"; target_id = $target } | Out-Null
        Rq @{ op = "open"; mode = "bogus"; target_id = $target } | Out-Null
        Rq @{ op = "open"; mode = "interactive_desktop"; target_id = $target } | Out-Null
        Rq @{ op = "open"; mode = "background_semantic"; target_id = "t-forged" } | Out-Null
        Rq @{ op = "open"; mode = "background_semantic" } | Out-Null
        $o = Rq @{ op = "open"; mode = "background_semantic"; target_id = $target }
        $sid = $o.result.session_id
        $state.sid = $sid
        Rq @{ op = "snapshot"; target_id = "other"; session_id = $sid } | Out-Null
        Rq @{ op = "snapshot"; target_id = $target; session_id = "s-nope" } | Out-Null
        Rq @{ op = "capture"; target_id = $target; session_id = $sid } | Out-Null
        Rq @{ op = "gesture"; target_id = $target; session_id = $sid } | Out-Null
        Rq @{ op = "prepare_input"; target_id = $target; session_id = $sid } | Out-Null
        $s1 = Rq @{ op = "snapshot"; target_id = $target; session_id = $sid }
        foreach ($e in $s1.result.elements) { $state.ids[$e.name] = $e }
        $state.rev = $s1.result.revision
        Rq @{ op = "snapshot"; target_id = $target; session_id = $sid } | Out-Null
        function Act($name, $action, $extra) {
            $req = @{ op = "act"; target_id = $state.target; session_id = $state.sid; element_id = $state.ids[$name].id; action = $action; expected_revision = $state.rev }
            foreach ($k in $extra.Keys) { $req[$k] = $extra[$k] }
            return Rq $req
        }
        function Refresh() {
            $s = Rq @{ op = "snapshot"; target_id = $state.target; session_id = $state.sid }
            $state.ids = @{}
            foreach ($e in $s.result.elements) { $state.ids[$e.name] = $e }
            $state.rev = $s.result.revision
        }
        Rq @{ op = "act"; target_id = $target; session_id = $sid; element_id = "e-nope"; action = "click"; expected_revision = $state.rev } | Out-Null
        Rq @{ op = "act"; target_id = $target; session_id = $sid; element_id = $state.ids["Fixture text"].id; action = "fill"; value = "x"; expected_revision = 0 } | Out-Null
        # Argument validation before any backend work.
        Act "Fixture text" "fill" @{} | Out-Null
        Act "Fixture text" "fill" @{ value = ('v' * 4097) } | Out-Null
        Act "Fixture text" "fill" @{ value = ("a" + [char]0 + "b") } | Out-Null
        Act "Fixture button" "click" @{ value = "x" } | Out-Null
        Act "Fixture button" "click" @{ checked = $true } | Out-Null
        Act "Fixture button" "click" @{ direction = "up" } | Out-Null
        Act "Fixture check" "check" @{} | Out-Null
        Act "Fixture scroll" "scroll" @{} | Out-Null
        Act "Fixture scroll" "scroll" @{ direction = "sideways" } | Out-Null
        Act "Fixture button" "explode" @{} | Out-Null
        Act "Fixture button" "click" @{ approved = $true } | Out-Null
        Act "Fixture button" "click" @{ approved = $false } | Out-Null
        Act "Fixture button" "click" @{ approved = "yes" } | Out-Null
        $bad = @{ op = "act"; request_id = "x"; target_id = $target; session_id = $sid; element_id = $state.ids["Fixture button"].id; action = "click"; expected_revision = "1" }
        Exchange $state (J $bad) | Out-Null
        $bad["expected_revision"] = 1.5
        Exchange $state (J $bad) | Out-Null
        $bad["expected_revision"] = 18446744073709551615
        Exchange $state ((J $bad) -replace '1\.84467440737096E\+19', '18446744073709551615') | Out-Null
        # Policy gates of the tier under test.
        Act "Unapproved control" "fill" @{ value = "x" } | Out-Null
        Act "Fixture text" "click" @{} | Out-Null
        Act "Read only" "fill" @{ value = "x" } | Out-Null
        foreach ($name in @($state.ids.Keys | Where-Object { $state.ids[$_].sensitive })) { Act $name "fill" @{ value = "x" } | Out-Null }
        Act "Delete record" "click" @{} | Out-Null
        Act "Delete record" "click" @{ approved = $true } | Out-Null
        # Semantic actions.
        Act "Fixture text" "fill" @{ value = "hello-adl" } | Out-Null
        Refresh
        Act "Fixture button" "click" @{} | Out-Null
        Refresh
        Act "Fixture check" "check" @{ checked = $true } | Out-Null
        Refresh
        Act "Fixture check" "check" @{ checked = $true } | Out-Null
        Act "Select beta" "select" @{} | Out-Null
        Refresh
        Act "Fixture scroll" "scroll" @{ direction = "down" } | Out-Null
        Refresh
        Rq @{ op = "close"; target_id = $target; session_id = $sid } | Out-Null
        Rq @{ op = "snapshot"; target_id = $target; session_id = $sid } | Out-Null
        Rq @{ op = "close"; target_id = $target; session_id = $sid } | Out-Null
        Rq @{ op = "discover" } | Out-Null
        $state.p.StandardInput.Close()
        if (-not $state.p.WaitForExit(10000)) { $state.p.Kill(); $state.log.Add("EXIT timeout") | Out-Null }
        else { $state.log.Add("EXIT " + $state.p.ExitCode) | Out-Null }
    }
    finally {
        if ($state.p -ne $null -and -not $state.p.HasExited) { $state.p.Kill() }
        if ($fx -ne $null -and -not $fx.HasExited) { $fx.Kill() }
    }
    return $state.log
}

function Run-Ghost([string]$exe) {
    $state = @{ log = New-Object System.Collections.ArrayList; map = @{}; p = $null }
    $state.p = Start-Helper $exe "--app-id ghost --app-path `"$findExe`" --controls-file `"$controls`""
    try {
        $d = Exchange $state (J @{ op = "discover"; request_id = "g1" })
        Exchange $state (J @{ op = "open"; request_id = "g2"; mode = "background_semantic"; target_id = "t-0123456789abcdef0123456789abcdef" }) | Out-Null
        $state.p.StandardInput.Close()
        [void]$state.p.WaitForExit(10000)
        $state.log.Add("EXIT " + $state.p.ExitCode) | Out-Null
    }
    finally { if (-not $state.p.HasExited) { $state.p.Kill() } }
    return $state.log
}

# Launch-argument contract: one-shot configuration failures and exit codes.
function Run-StartupCases([string]$exe) {
    $dir = Join-Path $LogDir "startup"
    New-Item -ItemType Directory -Force $dir | Out-Null
    $badJson = Join-Path $dir "bad.json"; Set-Content $badJson "{" -NoNewline
    $badRole = Join-Path $dir "role.json"; Set-Content $badRole '{"A":{"role":"slider","allowed":["click"]}}' -NoNewline
    $badAction = Join-Path $dir "action.json"; Set-Content $badAction '{"A":{"role":"button","allowed":["explode"]}}' -NoNewline
    $extraKey = Join-Path $dir "extra.json"; Set-Content $extraKey '{"A":{"role":"button","allowed":["click"],"x":1}}' -NoNewline
    $emptyAllowed = Join-Path $dir "empty-allowed.json"; Set-Content $emptyAllowed '{"A":{"role":"button","allowed":[]}}' -NoNewline
    $notObject = Join-Path $dir "array.json"; Set-Content $notObject '[]' -NoNewline
    $empty = Join-Path $dir "empty.json"; Set-Content $empty '' -NoNewline
    $big = Join-Path $dir "big.json"; Set-Content $big ('{"A":"' + ('a' * 70000) + '"}') -NoNewline
    $app = "--app-id fixture --app-path `"$findExe`""
    $cases = [ordered]@{
        "no arguments" = ""
        "unknown argument" = "--bogus"
        "missing app path" = "--app-id x"
        "relative app path" = "--app-id x --app-path find.exe"
        "app id too long" = "--app-id $('a' * 129) --app-path `"$findExe`""
        "missing option value" = "--app-id"
        "bad operation mode" = "$app --operation-mode weird"
        "mode with allow-all" = "$app --operation-mode standard --allow-all"
        "mode with controls" = "$app --operation-mode ask --controls-file `"$controls`""
        "nonexistent controls" = "$app --controls-file `"C:\nonexistent\controls.json`""
        "relative controls" = "$app --controls-file controls.json"
        "controls bad json" = "$app --controls-file `"$badJson`""
        "controls bad role" = "$app --controls-file `"$badRole`""
        "controls bad action" = "$app --controls-file `"$badAction`""
        "controls extra key" = "$app --controls-file `"$extraKey`""
        "controls empty allowed" = "$app --controls-file `"$emptyAllowed`""
        "controls not object" = "$app --controls-file `"$notObject`""
        "controls empty file" = "$app --controls-file `"$empty`""
        "controls too large" = "$app --controls-file `"$big`""
        "nonexistent executable" = "--app-id x --app-path `"C:\nonexistent\x.exe`""
        "interactive invalid" = "$app --interactive-config {"
        "interactive unknown field" = "$app --interactive-config {`"enabled`":true,`"surfaces`":[],`"x`":1}"
        "interactive enabled without visual" = "$app --interactive-config {`"enabled`":true,`"surfaces`":[]}"
        "interactive too large" = "$app --interactive-config {`"enabled`":false,`"p`":`"$('a' * 8200)`"}"
        "worker without lifecycle" = "$app --lifecycle-worker"
        "duplicate lifecycle" = "$app --lifecycle-enabled --lifecycle-enabled"
        "flag-like value is data" = "--app-id --allow-all --app-path `"$findExe`" --lifecycle-worker"
    }
    $results = New-Object System.Collections.ArrayList
    foreach ($name in $cases.Keys) {
        $p = Start-Helper $exe $cases[$name]
        $p.StandardInput.Close()
        $out = $p.StandardOutput.ReadToEnd()
        if (-not $p.WaitForExit(15000)) { $p.Kill(); $results.Add("$name :: timeout") | Out-Null; continue }
        $results.Add("$name :: exit $($p.ExitCode) :: " + $out.TrimEnd()) | Out-Null
    }
    return $results
}

$modes = [ordered]@{
    "controls-file" = "--controls-file `"$controls`""
    "standard-tier" = "--operation-mode standard"
    "ask-tier"      = "--operation-mode ask"
    "allow-all"     = "--allow-all"
}
$failures = 0
function Compare-Logs([string]$title, $a, $b) {
    $name = ($title -replace '[^\w-]', '_')
    $aPath = Join-Path $LogDir "$name.reference.txt"; $bPath = Join-Path $LogDir "$name.candidate.txt"
    Set-Content $aPath $a -Encoding UTF8; Set-Content $bPath $b -Encoding UTF8
    $diff = Compare-Object @($a) @($b) -SyncWindow 0
    if ($a.Count -eq $b.Count -and -not $diff) { Write-Host "PASS $title ($($a.Count) lines)"; return 0 }
    Write-Host "FAIL $title (reference $($a.Count) lines, candidate $($b.Count) lines; see $LogDir)"
    $n = [Math]::Min($a.Count, $b.Count)
    $shown = 0
    for ($i = 0; $i -lt $n -and $shown -lt 8; $i++) {
        if ($a[$i] -ne $b[$i]) { Write-Host "  [$i] ref: $($a[$i])"; Write-Host "  [$i] new: $($b[$i])"; $shown++ }
    }
    return 1
}

foreach ($mode in $modes.Keys) {
    $ref = Run-Sequence $Reference $modes[$mode]
    $new = Run-Sequence $Candidate $modes[$mode]
    $failures += Compare-Logs "sequence $mode" $ref $new
}
$failures += Compare-Logs "missing target (ghost)" (Run-Ghost $Reference) (Run-Ghost $Candidate)
$failures += Compare-Logs "startup arguments" (Run-StartupCases $Reference) (Run-StartupCases $Candidate)
if ($failures -gt 0) { Write-Host "$failures comparison(s) differ"; exit 1 }
Write-Host "all comparisons identical"
