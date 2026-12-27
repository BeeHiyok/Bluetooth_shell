# 发布一个版本：版本号只加一次，Windows 端和安卓端构建成同一个版本号，
# 分别发布到 win-server\ 和 APK\。
#
#   .\scripts\release.ps1                # 修复版本 +1（默认）
#   .\scripts\release.ps1 -Bump minor    # 中版本 +1（更新较少）
#   .\scripts\release.ps1 -Bump major    # 大版本 +1（新增了较多功能）
#   .\scripts\release.ps1 -Bump none     # 不改版本号，只重新构建当前版本
#   .\scripts\release.ps1 -SkipTests     # 不跑测试
#
# 版本号规则见 docs/VERSIONING.md。
[CmdletBinding()]
param(
    [ValidateSet('major', 'minor', 'patch', 'none')]
    [string]$Bump = 'patch',
    [switch]$SkipTests,
    [switch]$Incremental,
    [string]$Jdk = "F:\jdk-21.0.11"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'version.ps1')

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) { $env:Path = "$cargoBin;$env:Path" }

# --- 版本号只在这里加一次，两端共用 -----------------------------------------
$current = Get-ProjectVersion -Root $root
$version = Step-Version -Version $current -Part $Bump
if ($version -ne $current) {
    Set-ProjectVersion -Root $root -Version $version | Out-Null
    Write-Host "=== 版本号 $current -> $version ===" -ForegroundColor Cyan
} else {
    Write-Host "=== 版本号 $version（未变）===" -ForegroundColor Cyan
}

Push-Location $root
try {
    if (-not $SkipTests) {
        Write-Host ''
        Write-Host '--- 跑全量测试 ---' -ForegroundColor DarkGray
        cargo test --workspace
        if ($LASTEXITCODE -ne 0) { throw "测试失败，中止发布" }
    }
}
finally {
    Pop-Location
}

# --- Windows 端 --------------------------------------------------------------
Write-Host ''
Write-Host '--- 构建 Windows 端 ---' -ForegroundColor DarkGray
& (Join-Path $PSScriptRoot 'build.ps1') -Bump none
if ($LASTEXITCODE -ne 0) { throw "Windows 端构建失败" }

# --- 安卓端 ------------------------------------------------------------------
Write-Host ''
Write-Host '--- 构建安卓端 ---' -ForegroundColor DarkGray
$androidArgs = @{ Bump = 'none'; Jdk = $Jdk }
if ($Incremental) { $androidArgs['Incremental'] = $true }
& (Join-Path $PSScriptRoot 'build-android.ps1') @androidArgs
if ($LASTEXITCODE -ne 0) { throw "安卓端构建失败" }

# --- 汇总 --------------------------------------------------------------------
Write-Host ''
Write-Host "=== 版本 $version 发布完成 ===" -ForegroundColor Green
$serverDir = Join-Path $root 'win-server'
$apkDir = Join-Path $root 'APK'
foreach ($entry in @(
        @{ Dir = $serverDir; Filter = "*$version*" },
        @{ Dir = $apkDir; Filter = "*$version*" }
    )) {
    Get-ChildItem $entry.Dir -Filter $entry.Filter -ErrorAction SilentlyContinue |
        ForEach-Object { Write-Host ("  {0}  ({1:N0} bytes)" -f $_.FullName, $_.Length) }
}
