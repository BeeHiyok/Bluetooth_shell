# 构建**执行端**（android/server，`:server` 模块）并把 APK 放到 APK\server\
#
#   .\scripts\build-android-server.ps1              # 增量构建（开发时反复用这个）
#   .\scripts\build-android-server.ps1 -Clean       # 先 clean 再构建
#
# 为什么单独有这个脚本（2026-10-04）：
#   分叉里原来只有客户端那套构建脚本（build-android-miuix.ps1）✗ ——
#   而原工程的 build-android.ps1 默认去找**本目录**的 `.tools\android-sdk` /
#   `.tools\gradle-8.10.2` ✗，分叉里并没有下载那一套 ✓
#   用户明确说了：**工具链直接用原工程里已经下好的那份** ✓（只读，不改它 ✓）
#   —— 所以这个脚本把 `-AndroidSdk` / `-Gradle` / `-GradleHome` 默认指向原工程 ✓
#
# 版本号：**不碰**（`-Bump none` 的效果）✓ —— 执行端的版本号跟 Cargo.toml 走 ✓
#   测试期两端版本号允许不一致（原项目的规矩 ✓），要发布时才用原工程的 release.ps1 对齐 ✓
param(
    [string]$Jdk = 'F:\jdk-21.0.11',
    [string]$AndroidSdk = 'F:\AI\Bluetooth shell\.tools\android-sdk',
    [string]$Gradle = 'F:\AI\Bluetooth shell\.tools\gradle-8.10.2\bin\gradle.bat',
    [string]$GradleHome = 'F:\AI\Bluetooth shell\.tools\gradle-home',
    [switch]$Clean,
    [switch]$SkipRust
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

foreach ($required in @($Jdk, $AndroidSdk, $Gradle)) {
    if (-not (Test-Path $required)) {
        throw "missing toolchain component: $required"
    }
}

$env:JAVA_HOME = $Jdk
$env:ANDROID_HOME = $AndroidSdk
$env:ANDROID_SDK_ROOT = $AndroidSdk
$env:GRADLE_USER_HOME = $GradleHome
$env:ANDROID_USER_HOME = Join-Path $root '.tools\android-user-home'
$env:Path = "$(Join-Path $Jdk 'bin');$env:USERPROFILE\.cargo\bin;$env:Path"
New-Item -ItemType Directory -Force -Path $env:ANDROID_USER_HOME | Out-Null

if (-not $SkipRust) {
    Write-Host 'building the executor core (bshell-androidd) for arm64-v8a ...' -ForegroundColor DarkGray
    Push-Location $root
    try {
        # 在 bsh_miuix 根目录执行：.cargo\config.toml 里的 clang/sysroot 指向 C:\tools 下的 NDK ✓
        cargo build -p bshell-androidd --target aarch64-linux-android --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
}

$tasksLine = if ($Clean) { ':server:clean :server:assembleDebug' } else { ':server:assembleDebug' }
Write-Host "gradle $tasksLine ..." -ForegroundColor DarkGray
Push-Location (Join-Path $root 'android')
try {
    # ⚠️ 传任务名**别用数组 splat** ✗ —— 第 91 轮实测：`& $Gradle @tasks --console=plain`
    # 到 Gradle 手里变成了单独一枚 `:` ✗（报 "Cannot locate tasks that match ':'" ✓）
    # 也不带 `--no-daemon`：那样会 fork 一个一次性守护进程、每次重来更慢 ✓
    # 这里直接按分支写死参数、逐个字符串传 ✓ 最土但最不容易被 PowerShell 的参数解析坑 ✓
    if ($Clean) {
        & $Gradle --console=plain ':server:clean' ':server:assembleDebug'
    } else {
        & $Gradle --console=plain ':server:assembleDebug'
    }
    if ($LASTEXITCODE -ne 0) { throw "gradle failed ($LASTEXITCODE)" }
} finally {
    Pop-Location
}

$built = Join-Path $root 'android\server\build\outputs\apk\debug\server-debug.apk'
if (-not (Test-Path $built)) { throw "APK not found: $built" }
$outDir = Join-Path $root 'APK\server'
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$dest = Join-Path $outDir 'bsh-server-debug.apk'
Copy-Item $built $dest -Force
Write-Host "published $dest" -ForegroundColor Green
Write-Host "install: adb install -r `"$dest`"" -ForegroundColor Cyan
