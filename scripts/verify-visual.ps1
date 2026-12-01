<#
.SYNOPSIS
  One command for frame-exact visual verification (docs/VISUAL_VERIFICATION_PLAN.md).
  Starts an isolated Planor instance that tiles only the pattern windows, runs `planor-rec verify` against it with
  the observation stream on, stops the instance, and prints the verdict. The user's real daemon is not touched
  (separate PLANOR_INSTANCE, its own config dir; PlanorSentinel* classes are never tiled by the real daemon).
.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-visual.ps1 -Seconds 15 -Drive
#>
param(
  [int]$Seconds = 15,
  [int]$Windows = 3,
  [switch]$Drive,
  [switch]$IncludePointer,
  [switch]$IncludeTaskbar,
  [switch]$NoBuild,
  [string]$Out,
  # Self-test: a fault this run must catch. Planor-side (via PLANOR_FAULT, test mode only): offset, proxy_offset,
  # stall, drop_handoff. Verifier-side: stray_border, taskbar_border, skip_step.
  [string]$Inject,
  [switch]$NoCapture,
  # Add an always-on-top pattern window; the isolated Planor holes it (PLANOR_HOLES = its class).
  [switch]$Privileged,
  # P8: replay a recorded touchpad fixture into the isolated daemon in a loop for the whole run (touchpad flood).
  [switch]$Flood,
  # P11: host the always-on-top window in an elevated process started through inline `sudo`.
  [switch]$Elevated
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
if (-not $NoBuild) {
  cargo build --release --bin planor 2>&1 | Select-Object -Last 3
  if ($LASTEXITCODE -eq 0) { cargo build --release -p planor-rec 2>&1 | Select-Object -Last 3 }
  if ($LASTEXITCODE -ne 0) { throw "build failed" }
}
$exe = Join-Path $root 'target\release\planor.exe'
$rec = Join-Path $root 'target\release\planor-rec.exe'
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
if (-not $Out) { $Out = Join-Path $root "build\visual\$stamp" }
New-Item -ItemType Directory -Force $Out | Out-Null
$inst = "vv$PID"
$cfgDir = Join-Path $Out 'planor-home'
New-Item -ItemType Directory -Force (Join-Path $cfgDir 'planor') | Out-Null
# Isolated instance: tile only the verifier's pattern windows; ignore every other window.
$class = "PlanorSentinelVerify_p"   # prefix; the full class carries planor-rec's pid
$cfg = (Get-Content -Raw (Join-Path $root 'planor.example.toml')) + "`n[[rules]]`nprocess=`"planor-rec.exe`"`naction=`"tile`"`n[[rules]]`nclass=`"*`"`naction=`"ignore`"`n"
Set-Content -Path (Join-Path $cfgDir 'planor\planor.toml') -Value $cfg
$envBlock = @{ PLANOR_INSTANCE = $inst; PLANOR_TEST_MODE = '1'; APPDATA = $cfgDir; LOCALAPPDATA = $cfgDir }
if ($Privileged -or $Elevated) { $envBlock.PLANOR_HOLES = 'VVPrivilegedPattern' }
if ($Inject -in @('offset', 'proxy_offset', 'stall', 'drop_handoff', 'no_holes', 'no_park_wait', 'wrong_border')) { $envBlock.PLANOR_FAULT = $Inject }
foreach ($k in $envBlock.Keys) { Set-Item "env:$k" $envBlock[$k] }
$daemon = Start-Process -FilePath $exe -ArgumentList 'start' -PassThru -WindowStyle Hidden
try {
  Start-Sleep -Milliseconds 1200
  if ($daemon.HasExited) { throw "isolated planor exited (code $($daemon.ExitCode))" }
  $floodJob = $null
  if ($Flood) {
    $fx = Join-Path $root 'tests\fixtures\gestures\recorded\owner-guided-full-range.jsonl'
    $floodJob = Start-Job -ArgumentList $exe, $fx, $inst -ScriptBlock { param($e, $f, $i) $env:PLANOR_INSTANCE = $i; while ($true) { & $e gestures replay $f --gap-ms 0 2>&1 | Out-Null; Start-Sleep -Milliseconds 50 } }
  }
  $args = @('verify', '--out', $Out, '--seconds', $Seconds, '--windows', $Windows, '--planor', $exe)
  if ($Drive) { $args += '--drive' }
  if ($NoCapture) { $args += '--no-capture' }
  if ($Privileged) { $args += '--privileged' }
  if ($Elevated) { $args += '--elevated' }
  if ($IncludePointer) { $args += '--include-pointer' }
  if ($IncludeTaskbar) { $args += '--include-taskbar' }
  if ($Inject -in @('stray_border', 'taskbar_border', 'skip_step')) { $args += @('--inject', $Inject) }
  & $rec @args
  $code = $LASTEXITCODE
} finally {
  & $exe stop 2>$null | Out-Null
  Start-Sleep -Milliseconds 400
  if (-not $daemon.HasExited) { $daemon.Kill() }
  foreach ($k in $envBlock.Keys) { Remove-Item "env:$k" -ErrorAction SilentlyContinue }
}
$report = Join-Path $Out 'verify.json'
if (Test-Path $report) {
  $r = Get-Content -Raw $report | ConvertFrom-Json
  "verdict: $($r.verdict)  certified: {0:P1}" -f $r.certified_share
  $r.monitors | ForEach-Object { "  {0}: {1} frames, missed {2}, gpu p99 {3:N2} ms" -f $_.device, $_.frames, $_.missed_frames, $_.gpu_ms_p99 }
  if ($r.reasons.Count) { "  reasons: " + ($r.reasons -join '; ') }
  "  findings: " + (($r.findings_by_kind.PSObject.Properties | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' ')
  "  report: $report"
  if ($r.verdict -ne 'pass') { exit 1 }
} else { exit 2 }
