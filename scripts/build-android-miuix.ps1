# 构建 bsh_miuix（-m 分叉版）的安卓客户端，并按版本号发布到 bsh_miuix\APK\。
#
#   .\scripts\build-android-miuix.ps1                 # clean 构建 + 发布
#   .\scripts\build-android-miuix.ps1 -Bump minor     # 先把中版本 +1，再构建
#   .\scripts\build-android-miuix.ps1 -Bump none      # 不改版本号（开发时反复构建用这个）
#   .\scripts\build-android-miuix.ps1 -Incremental    # 更快，但 APK 里可能残留两份 .so
#   .\scripts\build-android-miuix.ps1 -SkipRust       # 只重跑 Gradle
#   .\scripts\build-android-miuix.ps1 -NoPublish      # 只编译，不往 APK\ 放
#
# 版本规则：和原版同一个来源（bsh_miuix\Cargo.toml 的 [workspace.package] version），
# 数值与原项目保持一致；-m 后缀**只**加在安卓的 versionName 和 APK 文件名上：
#   Cargo.toml : 1.43.17            （保持纯 x.y.z，versionCode 才能按数字推）
#   versionName: 1.43.17-m
#   产物       : bsh-android-1.43.17-m.apk
#
# 工具链与原工程**分开**（原工程零改动，连它的 .tools 都不写）：
#   Gradle / JDK / Android SDK / NDK  <- C:\tools
#   Gradle 依赖缓存（GRADLE_USER_HOME）<- E:\gradle-home
# 详见 .tools\TOOLCHAIN.md。
#
# 只编客户端：-m 版改的是发送端界面，执行端（android\server）保持原样，
# 那侧仍由原工程的 scripts\build-android.ps1 构建（测试期两侧版本号允许不一致）。
[CmdletBinding()]
param(
    # 默认值就是分叉版实际用的位置；要临时换工具链用参数覆盖，别改脚本。
    [string]$Jdk = 'C:\tools\jdk-21.0.11',
    [string]$AndroidSdk = 'C:\tools\android-sdk',
    [string]$GradleHome = 'E:\gradle-home',
    [string]$Gradle = 'C:\tools\gradle-9.8.0\bin\gradle.bat',
    [switch]$SkipRust,
    [switch]$Incremental,
    [switch]$NoPublish,
    [ValidateSet('major', 'minor', 'patch', 'none')]
    [string]$Bump = 'none'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'version.ps1')

# -m 后缀的唯一来源。它只出现在 versionName 与产物名里，绝不写进 Cargo.toml。
$suffix = '-m'

foreach ($required in @($Jdk, $AndroidSdk, $Gradle)) {
    if (-not (Test-Path $required)) {
        throw "缺少工具链组件: $required （见 .tools\TOOLCHAIN.md）"
    }
}

# 版本号：读写的是**分叉目录里**的 Cargo.toml，原工程那个不碰。
$current = Get-ProjectVersion -Root $root
$version = Step-Version -Version $current -Part $Bump
if ($version -ne $current) {
    Set-ProjectVersion -Root $root -Version $version | Out-Null
    Write-Host "版本号: $current -> $version" -ForegroundColor Cyan
} else {
    Write-Host "版本号: $version (未变)" -ForegroundColor DarkGray
}
Write-Host "安卓显示版本: $version$suffix" -ForegroundColor DarkGray

$env:JAVA_HOME = $Jdk
$env:ANDROID_HOME = $AndroidSdk
$env:ANDROID_SDK_ROOT = $AndroidSdk
# 这两个默认会指向 %USERPROFILE%，在工作区外且不可写（原版踩过）。
$env:GRADLE_USER_HOME = $GradleHome
$env:ANDROID_USER_HOME = Join-Path $GradleHome 'android-user-home'
$env:Path = "$(Join-Path $Jdk 'bin');$env:USERPROFILE\.cargo\bin;$env:Path"

New-Item -ItemType Directory -Force -Path $env:GRADLE_USER_HOME, $env:ANDROID_USER_HOME | Out-Null

if (-not $SkipRust) {
    Write-Host 'building the Rust core for arm64-v8a ...' -ForegroundColor DarkGray
    Push-Location $root
    try {
        # 在 bsh_miuix 根目录执行：.cargo\config.toml 是按当前目录向上查找的，
        # 而且那份配置里的 clang/sysroot 已经指向 C:\tools 下的 NDK。
        cargo build -p bshell-android --target aarch64-linux-android --release
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
    finally {
        Pop-Location
    }
}

Push-Location (Join-Path $root 'android-miuix')
try {
    # 重复的增量 assembleDebug 可能让 APK 里留下两份 libbshell_android.so
    # （约 340 KB 的浪费），所以默认先 clean。
    $tasks = if ($Incremental) { @('assembleDebug') } else { @(':app:clean', 'assembleDebug') }
    $gradleArgs = @('--no-daemon', '--console=plain') + $tasks
    & $Gradle @gradleArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
finally {
    Pop-Location
}

$apk = Join-Path $root 'android-miuix\app\build\outputs\apk\debug\app-debug.apk'
if (-not (Test-Path $apk)) {
    throw "构建完成但找不到 APK: $apk"
}

if ($NoPublish) {
    Write-Host ''
    Write-Host ("APK: {0} ({1:N0} bytes)" -f $apk, (Get-Item $apk).Length)
    exit 0
}

$publishDir = Join-Path $root 'APK'
New-Item -ItemType Directory -Force -Path $publishDir | Out-Null

$name = "bsh-android-$version$suffix.apk"
$dest = Join-Path $publishDir $name
Copy-Item $apk $dest -Force
Write-Host ("published {0}  ({1:N0} bytes)" -f $dest, (Get-Item $dest).Length) -ForegroundColor Green

# 顶层只留当前版本，旧产物挪到 APK\old\。
# **按确切文件名**保留，不能用通配符 —— 版本号 1.43.1 会把 1.43.17 也当成当前版本
# （原版踩过，见 docs/agent/07-hard-rules.md §4.14）。
$moved = Move-OldArtifacts -Dir $publishDir -KeepNames @($name)
if ($moved.Count -gt 0) {
    Write-Host ("{0} 个旧产物移到 APK\old\" -f $moved.Count) -ForegroundColor DarkGray
}

Write-Host ''
Write-Host 'APK\ 里的产物：'
Get-ChildItem $publishDir -Filter '*.apk' | Sort-Object Name |
    ForEach-Object { Write-Host ("  {0}" -f $_.Name) }
Write-Host ''
Write-Host ("安装: {0} install -r `"{1}`"" -f (Join-Path $AndroidSdk 'platform-tools\adb.exe'), $dest)
