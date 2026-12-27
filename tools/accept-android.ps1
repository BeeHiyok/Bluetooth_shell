# accept-android.ps1 - evidence collector for the session keep-alive acceptance run.
# Read-only except for -Action killclient. It never builds and never installs.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action ps
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action sessions
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action log -Lines 40
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action killclient
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action snaplog
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action crash
#   powershell -ExecutionPolicy Bypass -File tools\accept-android.ps1 -Action shot -Name step1
#
# Supply -Server and -Client using the serials from adb devices.
param(
  [Parameter(Mandatory = $true)][ValidateSet('ps','sessions','log','killclient','snaplog','crash','shot','status')]
  [string]$Action,
  [Parameter(Mandatory = $true)][string]$Server,
  [Parameter(Mandatory = $true)][string]$Client,
  [int]$Lines = 30,
  [string]$Name = 'shot'
)

$adb = 'C:\tools\android-sdk\platform-tools\adb.exe'
$pkgServer = 'com.bshell.server'
$pkgClient = 'com.bshell.sender.miuix'
$repo = Split-Path -Parent $PSScriptRoot
$tmp = Join-Path $repo '.tools\tmp'
if (-not (Test-Path $tmp)) { New-Item -ItemType Directory -Path $tmp -Force | Out-Null }

function AdbS([string]$cmd) { & $adb -s $Server shell $cmd 2>&1 }
function AdbC([string]$cmd) { & $adb -s $Client shell $cmd 2>&1 }

switch ($Action) {
  'status' {
    Write-Output '--- executor: pid / listening ports ---'
    AdbS "pidof $pkgServer"
    AdbS "netstat -ltn 2>/dev/null | grep -E '8899|8900'"
    Write-Output '--- client: pid (empty means app not running) ---'
    AdbC "pidof $pkgClient"
    Write-Output '--- executor: shell / sleep / tick processes (interpreter must survive a client disconnect) ---'
    AdbS "ps -A -o PID,PPID,ETIME,ARGS 2>/dev/null | grep -E 'sh |sleep|tick' | grep -v grep"
  }
  'ps' {
    Write-Output '--- executor processes (look for the interpreter and any background jobs) ---'
    AdbS "ps -A -o PID,PPID,ETIME,ARGS 2>/dev/null | grep -E 'sh |sleep|tick|seq' | grep -v grep"
    Write-Output '--- executor app pid ---'
    AdbS "pidof $pkgServer"
  }
  'sessions' {
    Write-Output '--- trigger report and read it back (must use -n, implicit broadcasts are dropped) ---'
    & $adb -s $Server shell "am broadcast -n $pkgServer/.CmdReceiver -a bsh.status" 2>&1 | Select-Object -Last 2
    Start-Sleep -Milliseconds 800
    & $adb -s $Server logcat -d -s BshServer:V 2>&1 | Select-String -Pattern 'BSH_STATUS|BSH_SESSIONS|BSH_SESSION' | Select-Object -Last 12
  }
  'log' {
    Write-Output "--- executor rust log, last $Lines lines (watch for 'exited with code 137', that is the old bug) ---"
    AdbS "run-as $pkgServer tail -n $Lines files/bsh-server.log"
  }
  'killclient' {
    Write-Output '--- simulating the user killing the client app ---'
    AdbC "am force-stop $pkgClient"
    Start-Sleep -Seconds 2
    Write-Output '--- client pid after force-stop (should be empty) ---'
    AdbC "pidof $pkgClient"
    Write-Output '--- executor processes right after (the interpreter must still be alive) ---'
    AdbS "ps -A -o PID,PPID,ETIME,ARGS 2>/dev/null | grep -E 'sh |sleep|tick' | grep -v grep"
  }
  'snaplog' {
    Write-Output '--- session log files on the executor ---'
    AdbS "run-as $pkgServer ls -l files/sessions"
    Write-Output '--- line counts ---'
    AdbS "run-as $pkgServer sh -c 'wc -l files/sessions/*.log'"
    Write-Output '--- tail of each log (last 6 lines) ---'
    AdbS "run-as $pkgServer sh -c 'for f in files/sessions/*.log; do echo \"== \$f\"; tail -n 6 \$f; done'"
  }
  'crash' {
    Write-Output '--- crash buffer on both devices (must be empty) ---'
    Write-Output 'executor:'
    & $adb -s $Server logcat -d -b crash 2>&1 | Select-Object -Last 12
    Write-Output 'client:'
    & $adb -s $Client logcat -d -b crash 2>&1 | Select-Object -Last 12
  }
  'shot' {
    $remote = "/sdcard/$Name.png"
    $local = Join-Path $tmp "$Name.png"
    & $adb -s $Client shell "screencap -p $remote" | Out-Null
    & $adb -s $Client pull $remote $local | Out-Null
    & $adb -s $Client shell "rm -f $remote" | Out-Null
    Write-Output ("screenshot: {0}  ({1} bytes)" -f $local, (Get-Item $local -ErrorAction SilentlyContinue).Length)
  }
}