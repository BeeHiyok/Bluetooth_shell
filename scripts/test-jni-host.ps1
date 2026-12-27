# Runs the Rust JNI bridge inside a desktop JVM.
#
# This is how the hand written JNINativeInterface table gets verified without a
# phone: the very same `bshell_android` cdylib is built for the host and loaded
# by a JVM whose class `com.bshell.sender.BshNative` declares the identical
# native methods. A wrong table index would call an unrelated JNI function and
# crash, so passing here means the bridge is sound.
#
#   .\scripts\test-jni-host.ps1
[CmdletBinding()]
param(
    [string]$Jdk = "F:\jdk-21.0.11"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) { $env:Path = "$cargoBin;$env:Path" }

if (-not (Test-Path "$Jdk\bin\java.exe")) {
    throw "no JDK at $Jdk (pass -Jdk <path>)"
}

Push-Location $root
try {
    Write-Host "building the Rust core for the host ..." -ForegroundColor DarkGray
    cargo build -p bshell-android --target x86_64-pc-windows-gnu --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $dll = Join-Path $root 'target\x86_64-pc-windows-gnu\release\bshell_android.dll'
    if (-not (Test-Path $dll)) { throw "the cdylib was not produced at $dll" }

    $out = Join-Path $root '.tools\jni-host-out'
    New-Item -ItemType Directory -Force -Path $out | Out-Null
    $src = Join-Path $root 'tools\jni-host-test'

    Write-Host "compiling the Java harness ..." -ForegroundColor DarkGray
    & "$Jdk\bin\javac.exe" -d $out `
        (Join-Path $src 'com\bshell\sender\BshNative.java') `
        (Join-Path $src 'HostTest.java')
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    # The MinGW built DLL needs its runtime next to it on PATH.
    $mingw = Join-Path $root '.tools\w64devkit\bin'
    if (Test-Path $mingw) { $env:Path = "$mingw;$env:Path" }

    Write-Host "running the host JVM test ..." -ForegroundColor DarkGray
    & "$Jdk\bin\java.exe" -cp $out HostTest $dll
    exit $LASTEXITCODE
}
finally {
    Pop-Location
}
