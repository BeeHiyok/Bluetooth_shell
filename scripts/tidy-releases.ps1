# 整理发布目录：顶层只留当前版本，旧产物挪到 old\ 子目录。
#
#   .\scripts\tidy-releases.ps1
#
# 正常情况下 build.ps1 / build-android.ps1 发布完就会自动做这件事，
# 这个脚本用于手工整理（比如从别处拷了旧版本进来）。
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'version.ps1')

$version = Get-ProjectVersion -Root $root
Write-Host "当前版本: $version" -ForegroundColor Cyan

$targets = @(
    @{
        Dir  = Join-Path $root 'APK'
        Keep = @("bsh-android-$version.apk")
    },
    @{
        Dir  = Join-Path $root 'win-server'
        Keep = @("bsh-server-$version.exe", "bsh-client-$version.exe")
    }
)

foreach ($target in $targets) {
    $moved = Move-OldArtifacts -Dir $target.Dir -KeepNames $target.Keep
    if ($moved.Count -gt 0) {
        Write-Host ("{0}: 移走 {1} 个旧产物 -> old\" -f $target.Dir, $moved.Count)
        $moved | ForEach-Object { Write-Host "    $_" }
    } else {
        Write-Host ("{0}: 没有需要移动的旧产物" -f $target.Dir)
    }
}

Write-Host ''
foreach ($target in $targets) {
    Write-Host "$($target.Dir)" -ForegroundColor Green
    Get-ChildItem $target.Dir -File | ForEach-Object { Write-Host ("  {0}" -f $_.Name) }
    $oldDir = Join-Path $target.Dir 'old'
    if (Test-Path $oldDir) {
        Write-Host "  old\"
        Get-ChildItem $oldDir -File | Sort-Object Name | ForEach-Object { Write-Host ("    {0}" -f $_.Name) }
    }
}
