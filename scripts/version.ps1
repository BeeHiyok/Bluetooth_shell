# 版本号工具。被 build.ps1 / build-android.ps1 / release.ps1 共用。
#
# 单一来源是 cargo 工作区 Cargo.toml 里的 [workspace.package] version。
# Windows 服务端和 Android APK 都从它读，所以同一版本的两端一定对得上；
# Android 那边的 build.gradle.kts 也直接解析同一个文件。
#
# 所有读写都显式指定 UTF-8，并且**按行锚定**——不用 `version\s*=` 这种子串正则，
# 否则会误伤同一段里的 `rust-version = "..."`。

function Get-ProjectVersion {
    param([Parameter(Mandatory)][string]$Root)

    $manifest = Join-Path $Root 'Cargo.toml'
    if (-not (Test-Path $manifest)) { throw "找不到 $manifest" }
    $lines = [IO.File]::ReadAllLines($manifest, [Text.Encoding]::UTF8)
    $inSection = $false
    foreach ($line in $lines) {
        if ($line -match '^\s*\[workspace\.package\]') { $inSection = $true; continue }
        if ($inSection -and $line -match '^\s*\[') { break }
        if ($inSection -and $line -match '^\s*version\s*=\s*"([^"]+)"') { return $Matches[1] }
    }
    throw "从 $manifest 的 [workspace.package] 里读不到版本号"
}

function Set-ProjectVersion {
    param(
        [Parameter(Mandatory)][string]$Root,
        [Parameter(Mandatory)][string]$Version
    )

    if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "版本号必须是 x.y.z 形式：'$Version'" }

    $manifest = Join-Path $Root 'Cargo.toml'
    $lines = [IO.File]::ReadAllLines($manifest, [Text.Encoding]::UTF8)
    $inSection = $false
    $done = $false
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $line = $lines[$i]
        if ($line -match '^\s*\[workspace\.package\]') { $inSection = $true; continue }
        if ($inSection -and $line -match '^\s*\[') { break }
        # 行首锚定：`rust-version = ...` 不会匹配
        if ($inSection -and -not $done -and $line -match '^\s*version\s*=') {
            $lines[$i] = "version = `"$Version`""
            $done = $true
        }
    }
    if (-not $done) { throw "$manifest 的 [workspace.package] 里没有 version 行" }

    # 不带 BOM：cargo 读的是纯 UTF-8
    [IO.File]::WriteAllLines($manifest, $lines, (New-Object System.Text.UTF8Encoding($false)))
    return $Version
}

# 按规则把一个版本号往上走一格。
function Step-Version {
    param(
        [Parameter(Mandatory)][string]$Version,
        [ValidateSet('major', 'minor', 'patch', 'none')][string]$Part = 'patch'
    )

    $pieces = $Version.Split('.')
    if ($pieces.Count -ne 3) { throw "版本号必须是 x.y.z 形式，现在是 '$Version'" }
    $major = [int]$pieces[0]
    $minor = [int]$pieces[1]
    $patch = [int]$pieces[2]

    switch ($Part) {
        'major' { $major++; $minor = 0; $patch = 0 }
        'minor' { $minor++; $patch = 0 }
        'patch' { $patch++ }
        'none' { }
    }
    return "$major.$minor.$patch"
}

# Android 的 versionCode 必须是递增整数，这里由 x.y.z 推出来。
function Get-AndroidVersionCode {
    param([Parameter(Mandatory)][string]$Version)
    $pieces = $Version.Split('.')
    return ([int]$pieces[0] * 10000) + ([int]$pieces[1] * 100) + [int]$pieces[2]
}

# 发布目录只留最新一版，旧产物挪到 <目录>\old\。
#
# 参数是「要留在顶层的确切文件名」，不用通配符——否则版本号 1.0.2 会把
# 1.0.20 的产物也当成当前版本。
function Move-OldArtifacts {
    param(
        [Parameter(Mandatory)][string]$Dir,
        [Parameter(Mandatory)][string[]]$KeepNames
    )

    if (-not (Test-Path $Dir)) { return @() }

    $moved = @()
    $oldDir = Join-Path $Dir 'old'
    foreach ($file in (Get-ChildItem $Dir -File)) {
        if ($KeepNames -contains $file.Name) { continue }
        if (-not (Test-Path $oldDir)) {
            New-Item -ItemType Directory -Force -Path $oldDir | Out-Null
        }
        $dest = Join-Path $oldDir $file.Name
        if (Test-Path $dest) { Remove-Item $dest -Force }
        Move-Item $file.FullName $dest -Force
        $moved += $file.Name
    }
    return $moved
}
