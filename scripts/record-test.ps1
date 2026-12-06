<#
.SYNOPSIS
  Record a live cargo scenario test cleanly with planor-rec, pause/resume the live daemon, and return focus to Paseo.
.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\record-test.ps1 -Out build\rec-anim -Test scn_animation -Filter "--skip","dump_open_and_close_frames" -Scan
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string]$Out,
  [string]$Test = "scn_animation",
  [string]$Filter = "",
  [string]$Skip = "",
  [int]$Monitor = 0,
  [int]$Fps = 60,
  [string]$Pipe = "rec-test",
  [int]$Repeat = 1,
  [switch]$NoRestart,
  [switch]$Scan
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$planor = Join-Path $root "target\release\planor.exe"
$rec = Join-Path $root "target\release\planor-rec.exe"

if (-not $NoRestart) {
  & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "rebuild-daemon.ps1")
  if ($LASTEXITCODE -ne 0) { throw "rebuild-daemon.ps1 failed ($LASTEXITCODE)" }
}

if (-not (Test-Path $rec)) {
  throw "planor-rec.exe not found at $rec; build with: cargo build --release -p planor-rec"
}

$ErrorActionPreference = "Continue"
& $rec stop --pipe $Pipe 2>&1 | Out-Null
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue

& $planor pause 2>&1 | Out-Null
$testExit = 0
$proc = $null
try {
  $proc = Start-Process -FilePath $rec -ArgumentList @("record", "--out", $Out, "--monitors", "$Monitor", "--fps", "$Fps", "--no-hotkeys", "--pipe", $Pipe) -PassThru -WindowStyle Hidden
  Start-Sleep -Milliseconds 1000

  $cargoArgs = @("test", "--test", $Test, "--", "--ignored", "--test-threads=1", "--nocapture")
  if ($Filter) {
    $cargoArgs += ($Filter -split '[\s,]+' | Where-Object { $_ })
  }
  if ($Skip) {
    foreach ($s in ($Skip -split '[\s,]+' | Where-Object { $_ })) {
      $cargoArgs += @("--skip", $s)
    }
  }
  for ($iter = 1; $iter -le $Repeat; $iter++) {
    if ($Repeat -gt 1) { Write-Output "=== Run $iter / $Repeat ===" }
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
      $testExit = $LASTEXITCODE
      break
    }
  }
  if ($proc -and -not $proc.HasExited) {
    & $rec stop --pipe $Pipe 2>&1 | Out-Null
    $proc.WaitForExit(120000) | Out-Null
  }
} finally {
  if ($proc -and -not $proc.HasExited) {
    & $rec stop --pipe $Pipe 2>&1 | Out-Null
    $proc.WaitForExit(120000) | Out-Null
  }
  & $planor resume 2>&1 | Out-Null
  $focusScript = Join-Path $PSScriptRoot "focus-paseo.ps1"
  if (Test-Path $focusScript) {
    & powershell -NoProfile -ExecutionPolicy Bypass -File $focusScript 2>&1 | Out-Null
  }
}

Get-ChildItem $Out -ErrorAction SilentlyContinue | Select-Object Name, Length | Format-Table -AutoSize

if ($Scan) {
  $video = Join-Path $Out "video-$Monitor.mp4"
  if (Test-Path $video) {
    & node (Join-Path $PSScriptRoot "scan-frames.mjs") $Out --monitor $Monitor
  }
}

exit $testExit
