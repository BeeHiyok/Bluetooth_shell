# 构建 Android APK，并按版本号发布到 APK\。
#
#   .\scripts\build-android.ps1                  # clean 构建 + 发布
#   .\scripts\build-android.ps1 -Bump minor      # 先把中版本 +1，再构建
#   .\scripts\build-android.ps1 -Bump none       # 不改版本号（开发时的反复构建用这个）
#   .\scripts\build-android.ps1 -Incremental     # 更快，但 APK 里可能残留两份 .so
#   .\scripts\build-android.ps1 -SkipRust        # 只重跑 Gradle
#   .\scripts\build-android.ps1 -NoPublish       # 只编译，不往 APK\ 放
#
# 版本号规则见 docs/VERSIONING.md，单一来源是 Cargo.toml。默认 -Bump none：
# 发布正式版本请用 .\scripts\release.ps1（两端同一个版本号）。
#
# 工具链（JDK / SDK / NDK / Gradle / Rust 的安卓标准库）见 docs/ANDROID.md，
# 装好之后整个流程不需要联网。
[CmdletBinding()]
param(
    [string]$Jdk = "F:\jdk-21.0.11",
    [switch]$SkipRust,
    [switch]$Incremental,
    [switch]$NoPublish,
    [ValidateSet('major', 'minor', 'patch', 'none')]
    [string]$Bump = 'none',
    # Only: 只编一侧。改客户端时不用连服务端一起编，反过来也一样——
    # 两个 APK 各自独立，版本号在测试期允许不一致（发布时才对齐）。
    #   both = 两个都编（发布用）/ app = 只编发送端 / server = 只编执行端
    [ValidateSet('both', 'app', 'server')]
    [string]$Only = 'both'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'version.ps1')

$androidHome = Join-Path $root '.tools\android-sdk'
$gradle = Join-Path $root '.tools\gradle-8.10.2\bin\gradle.bat'

foreach ($required in @($Jdk, $androidHome, $gradle)) {
    if (-not (Test-Path $required)) {
        throw "missing toolchain component: $required (see docs/ANDROID.md)"
    }
}

$current = Get-ProjectVersion -Root $root
$version = Step-Version -Version $current -Part $Bump
if ($version -ne $current) {
    Set-ProjectVersion -Root $root -Version $version | Out-Null
    Write-Host "版本号: $current -> $version" -ForegroundColor Cyan
} else {
    Write-Host "版本号: $version (未变)" -ForegroundColor DarkGray
}

$env:JAVA_HOME = $Jdk
$env:ANDROID_HOME = $androidHome
$env:ANDROID_SDK_ROOT = $androidHome
# Both of these would otherwise default to %USERPROFILE%, which is outside the
# workspace and not writable here.
$env:GRADLE_USER_HOME = Join-Path $root '.tools\gradle-home'
$env:ANDROID_USER_HOME = Join-Path $root '.tools\android-user-home'
$env:Path = "$env:USERPROFILE\.cargo\bin;$Jdk\bin;$env:Path"

New-Item -ItemType Directory -Force -Path $env:GRADLE_USER_HOME, $env:ANDROID_USER_HOME | Out-Null

if (-not $SkipRust) {
    Write-Host "building the Rust cores for arm64-v8a ..." -ForegroundColor DarkGray
    Push-Location $root
    try {
        # :app 是发送端（bshell-android），:server 是执行端（bshell-androidd）。
        # 只编要的那一侧：另一个 crate 没改动时编它是纯浪费。
        $crates = switch ($Only) {
            'app' { @('-p', 'bshell-android') }
            'server' { @('-p', 'bshell-androidd') }
            default { @('-p', 'bshell-android', '-p', 'bshell-androidd') }
        }
        cargo build @crates --target aarch64-linux-android --release
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    finally {
        Pop-Location
    }
}

Push-Location (Join-Path $root 'android')
try {
    # A repeated incremental `assembleDebug` can end up with two copies of
    # libbshell_android.so in the APK (about 340 KB of waste), so clean by
    # default.
    $tasks = switch ($Only) {
        'app' { if ($Incremental) { @('assembleDebug') } else { @(':app:clean', 'assembleDebug') } }
        'server' { if ($Incremental) { @(':server:assembleDebug') } else { @(':server:clean', ':server:assembleDebug') } }
        default {
            if ($Incremental) { @('assembleDebug', ':server:assembleDebug') }
            else { @('clean', 'assembleDebug', ':server:assembleDebug') }
        }
    }
    & $gradle --no-daemon --console=plain @tasks
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
finally {
    Pop-Location
}

# 只编一侧时，另一侧的 APK 可能根本没生成，所以别再无条件检查发送端那个。
$appApk = Join-Path $root 'android\app\build\outputs\apk\debug\app-debug.apk'
$serverApk = Join-Path $root 'android\server\build\outputs\apk\debug\server-debug.apk'
if ($Only -ne 'server' -and -not (Test-Path $appApk)) {
    throw "构建完成但找不到 APK: $appApk"
}
if ($Only -ne 'app' -and -not (Test-Path $serverApk)) {
    throw "构建完成但找不到 APK: $serverApk"
}

if ($NoPublish) {
    Write-Host ''
    if ($Only -ne 'server') {
        Write-Host ("APK: {0} ({1:N0} bytes)" -f $appApk, (Get-Item $appApk).Length)
    }
    if ($Only -ne 'app') {
        Write-Host ("APK: {0} ({1:N0} bytes)" -f $serverApk, (Get-Item $serverApk).Length)
    }
    exit 0
}

$publishDir = Join-Path $root 'APK'
New-Item -ItemType Directory -Force -Path $publishDir | Out-Null

# 发送端和执行端是两个 APK，按角色命名。只编一侧时只发布那一侧——
# 另一侧的旧 APK 留在 APK\ 里不动（它的版本号可能和这一侧不一样，
# 测试期允许这样；发布时才用 -Only both 对齐）。
$artifacts = @()
if ($Only -ne 'server') {
    $artifacts += @{
        Source = $appApk
        Name   = "bsh-android-$version.apk"
    }
}
if ($Only -ne 'app') {
    $artifacts += @{
        Source = $serverApk
        Name   = "bsh-server-android-$version.apk"
    }
}

foreach ($artifact in $artifacts) {
    if (-not (Test-Path $artifact.Source)) {
        throw "构建完成但找不到 APK: $($artifact.Source)"
    }
    $dest = Join-Path $publishDir $artifact.Name
    Copy-Item $artifact.Source $dest -Force
    Write-Host ("published {0}  ({1:N0} bytes)" -f $dest, (Get-Item $dest).Length) -ForegroundColor Green
}

# 顶层只留当前版本，旧产物挪到 APK\old\。
#
# **两个角色都保留**，不是只留「本次编出来的那些」：只编一侧时，另一侧那个
# 同版本 APK 还在顶层，它并不是旧产物。以前这里只 keep 本次的产物，于是
# `-Only app` 会把服务端 APK 一起搬进 old\ —— 实测踩过，别改回去。
$keep = @(
    "bsh-android-$version.apk",
    "bsh-server-android-$version.apk"
) + ($artifacts | ForEach-Object { $_.Name })
$moved = Move-OldArtifacts -Dir $publishDir -KeepNames $keep
if ($moved.Count -gt 0) {
    Write-Host ("{0} 个旧产物移到 APK\old\" -f $moved.Count) -ForegroundColor DarkGray
}

Write-Host ''
Write-Host "APK\ 里的产物："
Get-ChildItem $publishDir -Filter '*.apk' | Sort-Object Name |
    ForEach-Object { Write-Host ("  {0}" -f $_.Name) }
Write-Host ''
Write-Host ("安装: {0} install -r `"{1}`"" -f (Join-Path $androidHome 'platform-tools\adb.exe'), $dest)
