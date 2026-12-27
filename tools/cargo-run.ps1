# cargo-run.ps1 - run ONE cargo command, serialized ACROSS processes by a file lock,
# with a hard timeout, and with the two known environment traps fixed.
#
# Usage (from the repo root):
# RECOMMENDED, pass everything as one quoted string so PowerShell cannot eat -p:
#   powershell -ExecutionPolicy Bypass -File tools\cargo-run.ps1 -ArgsLine "check -p bshell-core"
#   powershell -ExecutionPolicy Bypass -File tools\cargo-run.ps1 -ArgsLine "test -p bshell-core --test session_keepalive"
#
# Do NOT use the --% token together with a pipe or 2>&1: after --% PowerShell stops
# parsing, so "2>&1" and the pipe characters are passed to cargo as arguments and cargo
# fails with "unexpected argument".
#
# Exit codes: 0 = ok, 1 = compile or test failed, 2 = bad usage, 3 = busy (lock not
# acquired in time), 4 = timeout (stuck, killed).
#
# Why a lock file: several agents share one target directory. Checking for running
# cargo processes is not enough, two agents can start in the same second and then
# deadlock on the cargo file lock. The lock below is atomic (CreateNew + Share.None)
# and is released automatically if this process dies, so it cannot deadlock forever.
#
# Environment traps fixed here:
#   a) The default Temp dir is not writable, gcc then fails to create temp files and
#      every test link fails. TEMP/TMP/TMPDIR point into target\linktmp.
#   b) A Start-Job child does not inherit C:\Windows\System32 in PATH, so cmd.exe is
#      not found and every shell-session test fails or times out.
param(
  [string]$ArgsLine = '',
  [Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs
)
if ($ArgsLine) { $CargoArgs = @($ArgsLine -split '\s+' | Where-Object { $_ -ne '' }) }

$ErrorActionPreference = 'Continue'
$Repo = Split-Path -Parent $PSScriptRoot
$TimeoutSec = 300
$LockWaitSec = 900
$LockFile = Join-Path $Repo 'target\.bsh-cargo.lock'
$LinkTmp = Join-Path $Repo 'target\linktmp'
$BasePath = "$env:SystemRoot\System32;$env:SystemRoot;$env:USERPROFILE\.cargo\bin"

function Get-BuildProcs { Get-Process cargo, rustc -ErrorAction SilentlyContinue }

if (-not $CargoArgs -or $CargoArgs.Count -eq 0) { Write-Output 'No cargo arguments given.'; exit 2 }
if (-not (Test-Path $LinkTmp)) { New-Item -ItemType Directory -Path $LinkTmp -Force | Out-Null }

# Step 1: clear idle leftovers so a previous crash cannot hold the directory.
$left = Get-BuildProcs
if ($left) {
  foreach ($p in $left) {
    $cpu = [math]::Round($p.CPU, 1)
    Write-Output ("leftover: pid={0} name={1} cpu={2}s started={3}" -f $p.Id, $p.ProcessName, $cpu, $p.StartTime.ToString('HH:mm:ss'))
    if ($cpu -lt 5) { Stop-Process -Id $p.Id -Force; Write-Output '  killed: idle leftover' }
  }
  Start-Sleep -Seconds 2
}

# Step 2: acquire the cross-process lock.
$lockStream = $null
$deadline = (Get-Date).AddSeconds($LockWaitSec)
while (-not $lockStream -and ((Get-Date) -lt $deadline)) {
  try {
    $lockStream = [System.IO.File]::Open($LockFile, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
    $lockStream.SetLength(0)
    $w = New-Object System.IO.StreamWriter($lockStream)
    $w.Write(("pid={0} at={1}" -f $PID, (Get-Date).ToString('HH:mm:ss')))
    $w.Flush()
  } catch {
    $age = 0
    if (Test-Path $LockFile) { $age = [int]((Get-Date) - (Get-Item $LockFile).LastWriteTime).TotalSeconds }
    if ($age -gt 900) { Remove-Item $LockFile -Force -ErrorAction SilentlyContinue; Write-Output 'removed stale lock'; continue }
    Write-Output ("waiting for the build lock, held for {0}s ..." -f $age)
    Start-Sleep -Seconds 5
  }
}
if (-not $lockStream) { Write-Output 'RESULT: BUSY (could not acquire the build lock in time). Not started.'; exit 3 }

try {
  Write-Output ("RUN: cargo {0}   timeout={1}s   jobs=16" -f ($CargoArgs -join ' '), $TimeoutSec)
  $job = Start-Job -ScriptBlock {
    param($repo, $cargs, $basePath, $linkTmp)
    Set-Location $repo
    $env:Path = $basePath + ';' + $env:Path
    $env:CARGO_BUILD_JOBS = '16'
    $env:TEMP = $linkTmp
    $env:TMP = $linkTmp
    $env:TMPDIR = $linkTmp
    & cargo @cargs 2>&1
  } -ArgumentList $Repo, (,$CargoArgs), $BasePath, $LinkTmp

  if (Wait-Job $job -Timeout $TimeoutSec) {
    $out = Receive-Job $job
    Remove-Job $job -Force
    $out | Select-Object -Last 60
    $errs = @($out | Where-Object { $_ -match '^error' })
    $failed = @($out | Where-Object { $_ -match 'test result: FAILED|panicked at' })
    if ($errs.Count -gt 0) { Write-Output ("RESULT: FAILED ({0} error lines)" -f $errs.Count); exit 1 }
    if ($failed.Count -gt 0) { Write-Output ("RESULT: TESTS FAILED ({0} markers)" -f $failed.Count); exit 1 }
    Write-Output 'RESULT: OK'
    exit 0
  }

  Stop-Job $job
  Remove-Job $job -Force
  Get-BuildProcs | Stop-Process -Force -ErrorAction SilentlyContinue
  Write-Output ("RESULT: TIMEOUT after {0}s. Killed cargo and rustc." -f $TimeoutSec)
  Write-Output 'The build is STUCK, not merely slow. Report it and stop; suspect the source.'
  exit 4
}
finally {
  if ($lockStream) {
    try { $lockStream.Close(); $lockStream.Dispose() } catch { }
  }
  Remove-Item $LockFile -Force -ErrorAction SilentlyContinue
}