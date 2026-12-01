<#
.SYNOPSIS
  Self-test of the visual verifier: every injected fault must be caught by its check, and clean runs must report
  zero Planor findings (docs/VISUAL_VERIFICATION_PLAN.md, phase 9).
.DESCRIPTION
  Runs scripts\verify-visual.ps1 once per fault with -Inject, then -Clean times without. Writes
  build\visual\faults-<stamp>.json with one row per run: fault, expected kinds, found kinds, caught (bool).
.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\verify-visual-faults.ps1 -Seconds 8 -Clean 5
#>
param(
  [int]$Seconds = 8,
  [int]$Clean = 5,
  [string]$Only,
  [switch]$NoBuild
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
# fault -> (needs driving?, any of these finding kinds proves it was caught)
$matrix = [ordered]@{
  offset         = @{ drive = $true;  kinds = @('off_plan') }
  proxy_offset   = @{ drive = $true;  kinds = @('stand_in_misplaced') }
  stall          = @{ drive = $true;  kinds = @('render_stall') }
  drop_handoff   = @{ drive = $true;  kinds = @('stand_in_hole') }
  stray_border   = @{ drive = $false; kinds = @('unexpected_pixels') }
  taskbar_border = @{ drive = $false; kinds = @('border_on_taskbar') }
  skip_step      = @{ drive = $false; kinds = @('content_skipped') }
  no_holes       = @{ drive = $true;  kinds = @('privileged_covered') }
  no_park_wait   = @{ drive = $true;  kinds = @('stand_in_torn', 'stand_in_misplaced') }
  wrong_border   = @{ drive = $true;  kinds = @('border_mismatch') }
}
if (-not $NoBuild) {
  cargo build --release --bin planor -p planor-rec --bin planor-rec 2>&1 | Select-Object -Last 2
  if ($LASTEXITCODE -ne 0) { throw "build failed" }
}
Add-Type -AssemblyName System.Windows.Forms
$park = { [System.Windows.Forms.Cursor]::Position = New-Object System.Drawing.Point(5, 5) }
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$rows = @()
function Run-One([string]$name, [string]$inject, [bool]$drive) {
  & $park
  $out = Join-Path $root "build\visual\$stamp-$name"
  $a = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (Join-Path $root 'scripts\verify-visual.ps1'),
    '-Seconds', $Seconds, '-NoBuild', '-Out', $out)
  if ($drive) { $a += '-Drive' }
  # Every run carries the always-on-top pattern window: privileged-app coverage is checked in all of them.
  $a += '-Privileged'
  if ($inject) { $a += @('-Inject', $inject) }
  & powershell @a | Out-Null
  $r = Get-Content -Raw (Join-Path $out 'verify.json') | ConvertFrom-Json
  $kinds = @($r.findings_by_kind.PSObject.Properties | ForEach-Object { $_.Name })
  [pscustomobject]@{ run = $name; verdict = $r.verdict; kinds = $kinds; reasons = $r.reasons; dir = $out }
}
foreach ($f in $matrix.Keys) {
  if ($Only -and $f -ne $Only) { continue }
  $m = $matrix[$f]
  $res = Run-One "fault-$f" $f $m.drive
  $caught = @($res.kinds | Where-Object { $m.kinds -contains $_ }).Count -gt 0
  $rows += [pscustomobject]@{ fault = $f; expected = ($m.kinds -join ','); found = ($res.kinds -join ','); caught = $caught; verdict = $res.verdict; dir = $res.dir }
  "{0,-15} caught={1,-5} verdict={2,-10} found={3}" -f $f, $caught, $res.verdict, ($res.kinds -join ',')
}
if (-not $Only) {
  $notPlanor = @('missed_frame', 'test_window_skip', 'foreign_window', 'capture_gap_skip', 'render_stall_minor')
  for ($i = 1; $i -le $Clean; $i++) {
    $res = Run-One "clean-$i" $null $true
    $planor = @($res.kinds | Where-Object { $notPlanor -notcontains $_ })
    $rows += [pscustomobject]@{ fault = "clean-$i"; expected = ''; found = ($res.kinds -join ','); caught = ($planor.Count -eq 0); verdict = $res.verdict; dir = $res.dir }
    "{0,-15} zero={1,-5} verdict={2,-10} found={3} {4}" -f "clean-$i", ($planor.Count -eq 0), $res.verdict, ($res.kinds -join ','), ($res.reasons -join '; ')
  }
}
$report = Join-Path $root "build\visual\faults-$stamp.json"
$rows | ConvertTo-Json -Depth 4 | Set-Content $report
$bad = @($rows | Where-Object { -not $_.caught }).Count
"faults report: $report  ($bad of $($rows.Count) rows failed)"
if ($bad -gt 0) { exit 1 }
