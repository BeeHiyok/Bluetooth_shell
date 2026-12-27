# Starts the Windows execution end with sane defaults.
#
#   .\scripts\run-server.ps1                      # Bluetooth, exec mode
#   .\scripts\run-server.ps1 -Transport tcp       # TCP on 127.0.0.1:8765
#   .\scripts\run-server.ps1 -SelfTest            # prove the SDP record is published
#   .\scripts\run-server.ps1 -Token my-secret-token -DenyPreset
[CmdletBinding()]
param(
    [ValidateSet('bt', 'tcp')]
    [string]$Transport = 'bt',
    [string]$Token,
    [ValidateSet('exec', 'shell')]
    [string]$Mode = 'exec',
    [string]$Shell = 'cmd',
    [int]$TimeoutMs = 0,
    [string]$TcpAddr = '127.0.0.1:8765',
    [string]$Channel = 'auto',
    [switch]$DenyPreset,
    [switch]$SelfTest,
    [switch]$NoAuth,
    [ValidateSet('error', 'warn', 'info', 'debug', 'trace')]
    [string]$LogLevel = 'info'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$exe = Join-Path $root 'target\x86_64-pc-windows-gnu\release\bsh-server.exe'
if (-not (Test-Path $exe)) {
    $exe = Join-Path $root 'target\x86_64-pc-windows-gnu\debug\bsh-server.exe'
}
if (-not (Test-Path $exe)) {
    throw "bsh-server.exe not found. Run .\scripts\build.ps1 first."
}

$serverArgs = @(
    '--transport', $Transport,
    '--mode', $Mode,
    '--shell', $Shell,
    '--channel', $Channel,
    '--log-level', $LogLevel
)
if ($Transport -eq 'tcp') { $serverArgs += @('--tcp-addr', $TcpAddr) }
if ($TimeoutMs -gt 0) { $serverArgs += @('--timeout-ms', "$TimeoutMs") }
if ($DenyPreset) { $serverArgs += '--deny-preset', 'dangerous' }
if ($SelfTest) { $serverArgs += '--bt-self-test' }
if ($NoAuth) { $serverArgs += '--no-auth' }
elseif ($Token) { $serverArgs += @('--token', $Token) }
# Without --token the server generates a random one and prints it in the banner.

Write-Host "running: $exe $($serverArgs -join ' ')" -ForegroundColor DarkGray
& $exe @serverArgs
exit $LASTEXITCODE
