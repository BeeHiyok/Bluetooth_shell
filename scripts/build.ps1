# 构建 Windows 端（bsh-server / bsh-client），并把产物按版本号发布到 win-server\。
#
#   .\scripts\build.ps1                     # release 构建 + 发布
#   .\scripts\build.ps1 -Bump minor          # 先把中版本 +1，再构建
#   .\scripts\build.ps1 -Bump none           # 不改版本号（开发时的反复构建用这个）
#   .\scripts\build.ps1 -DebugBuild          # debug 构建
#   .\scripts\build.ps1 -Test                # 先跑全量测试
#   .\scripts\build.ps1 -NoPublish           # 只编译，不往 win-server\ 放
#
# 版本号规则见 docs/VERSIONING.md。默认 -Bump none：发布正式版本请用
# .\scripts\release.ps1（它会把 Windows 端和安卓端一起构建成同一个版本号）。
#
# PowerShell 若提示「禁止运行脚本」，用：
#   powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build.ps1
[CmdletBinding()]
param(
    [switch]$DebugBuild,
    [switch]$Test,
    [switch]$NoPublish,
    [ValidateSet('major', 'minor', 'patch', 'none')]
    [string]$Bump = 'none'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'version.ps1')

# rustup's shims live here but are not on PATH in a fresh shell.
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) { $env:Path = "$cargoBin;$env:Path" }

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "cargo was not found. Install Rust or add $cargoBin to PATH."
}

$current = Get-ProjectVersion -Root $root
$version = Step-Version -Version $current -Part $Bump
if ($version -ne $current) {
    Set-ProjectVersion -Root $root -Version $version | Out-Null
    Write-Host "版本号: $current -> $version" -ForegroundColor Cyan
} else {
    Write-Host "版本号: $version (未变)" -ForegroundColor DarkGray
}

# cargo reads .cargo/config.toml from the current directory upward, so the
# build must run from the workspace root.
Push-Location $root
try {
    if ($Test) {
        cargo test --workspace
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    $profile = if ($DebugBuild) { 'debug' } else { 'release' }
    $cargoArgs = @('build')
    if (-not $DebugBuild) { $cargoArgs += '--release' }

    cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $out = Join-Path $root "target\x86_64-pc-windows-gnu\$profile"

    if (-not $NoPublish) {
        $publishDir = Join-Path $root 'win-server'
        New-Item -ItemType Directory -Force -Path $publishDir | Out-Null
        foreach ($name in @('bsh-server', 'bsh-client')) {
            $exe = Join-Path $out "$name.exe"
            if (Test-Path $exe) {
                $dest = Join-Path $publishDir "$name-$version.exe"
                Copy-Item $exe $dest -Force
                Write-Host ("  published {0}  ({1:N0} bytes)" -f $dest, (Get-Item $dest).Length)
            }
        }
        # 顶层只留当前版本，旧产物挪到 win-server\old\
        $moved = Move-OldArtifacts -Dir $publishDir -KeepNames @(
            "bsh-server-$version.exe", "bsh-client-$version.exe"
        )
        if ($moved.Count -gt 0) {
            Write-Host ("  {0} 个旧产物移到 win-server\old\" -f $moved.Count) -ForegroundColor DarkGray
        }

        Write-Host ''
        Write-Host "win-server\ 里的产物：" -ForegroundColor Green
        Get-ChildItem $publishDir -Filter '*.exe' | Sort-Object Name |
            ForEach-Object { Write-Host ("  {0}" -f $_.Name) }
    } else {
        Write-Host ''
        Write-Host "artifacts in $out :"
        Get-ChildItem -Path $out -Filter 'bsh-*.exe' -ErrorAction SilentlyContinue |
            ForEach-Object { Write-Host ("  {0}  ({1:N0} bytes)" -f $_.Name, $_.Length) }
    }
}
finally {
    Pop-Location
}
