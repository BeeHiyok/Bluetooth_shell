# bsh-adb.ps1 — 用 adb 控制蓝牙命令执行端 / 发送端
#
# 无头设备（电视盒子、车机、开发板）重启之后没人能点界面，全靠这个脚本。
# 详细参数说明见 docs/ADB-CONTROL.md。
#
# 用法示例：
#   .\scripts\bsh-adb.ps1 -Action status                    # 两端都报状态
#   .\scripts\bsh-adb.ps1 -Action config -Token EXAMPLE_ONLY_CHANGE_ME    # 配执行端
#   .\scripts\bsh-adb.ps1 -Action wifi -WifiPort 8899       # 开 WiFi 通道
#   .\scripts\bsh-adb.ps1 -Action list -Remote /sdcard      # 列执行端目录
#   .\scripts\bsh-adb.ps1 -Action push -Local a.apk         # 传文件过去
#
# 设备用 -Server / -Client 指定 adb 序列号；只接了一台时可以留空。

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('status', 'config', 'start', 'stop', 'wifi', 'wifistop',
                 'list', 'push', 'pull', 'report', 'disconnect', 'grants')]
    [string]$Action,

    [string]$Server = '',
    [string]$Client = '',

    [string]$Token = '',
    [string]$Cwd = '',
    [int]$Mode = -1,
    [int]$AsRoot = -1,
    [int]$AllowUnpaired = -1,
    [int]$WifiPort = 8899,

    [AllowEmptyString()][string]$Host_ = '',
    [int]$Port = 8899,
    [string]$Local = '',
    [AllowEmptyString()][string]$Remote = '',
    [int]$Threads = 8,
    [ValidateSet('auto', 'bt', 'wifi')]
    [string]$Transport = 'auto',
    [AllowEmptyString()][string]$Connect = ''
)

$ErrorActionPreference = 'Stop'
$PKG_SERVER = 'com.bshell.server'
$PKG_CLIENT = 'com.bshell.sender'
$TAG_SERVER = 'BshServer'
$TAG_CLIENT = 'BshClient'

function Invoke-Adb {
    param([string]$Device, [string[]]$AdbArgs)
    $full = @()
    if ($Device) { $full += @('-s', $Device) }
    $full += $AdbArgs
    $out = & adb @full 2>&1
    return ($out -join "`n")
}

function Get-ServerArgs { if ($Server) { @('-s', $Server) } else { @() } }
function Get-ClientArgs { if ($Client) { @('-s', $Client) } else { @() } }

function Send-ServerIntent {
    param([string]$Action, [string[]]$Extra = @())
    # 用**广播**而不是 start-foreground-service：动作名短得多，手打好记。
    #
    # 必须带 `-n` 指定组件。Android 8 起，清单里注册的接收器收不到隐式广播
    # （`am broadcast` 会回一句 "Broadcast completed: result=0"，然后什么都
    # 不发生——静默失败）。实测加 `-p 包名` 也不行，只有 `-n` 能真正送达。
    $args = (Get-ServerArgs) + @(
        'shell', 'am', 'broadcast',
        '-a', $Action, '-n', "$PKG_SERVER/.CmdReceiver"
    ) + $Extra
    Invoke-Adb -AdbArgs $args | Out-Null
}

function Send-ClientIntent {
    param([string[]]$Extra = @())
    # **先强停再启动。**
    #
    # 不这么做的话，第二条命令会被系统当成「已在前台的实例」直接投递过去
    # （`am start` 会打印 "intent has been delivered to currently running
    # top-most instance"），而这条 ROM 上新意图并不能可靠地重新触发动作——
    # 结果是**静默无效**，最难查。
    #
    # 强停一下代价很小（不到一秒），换来的是「每条命令都确实执行」。
    if ($Client) {
        Invoke-Adb -Device $Client -AdbArgs @('shell', 'am', 'force-stop', $PKG_CLIENT) | Out-Null
        Start-Sleep -Milliseconds 600
    }
    $args = (Get-ClientArgs) + @('shell', 'am', 'start', '-n', "$PKG_CLIENT/.MainActivity") + $Extra
    Invoke-Adb -AdbArgs $args | Out-Null
}

function Show-ServerLog {
    param([string]$Pattern = 'BSH_STATUS|adb 配置|WiFi|监听|接入')
    $args = (Get-ServerArgs) + @('shell', 'logcat', '-d', '-s', $TAG_SERVER)
    (Invoke-Adb -AdbArgs $args) -split "`n" | Where-Object { $_ -match $Pattern } | Select-Object -Last 12
}

function Show-ClientLog {
    param([string]$Pattern = 'BSH_STATUS|BSH_LIST')
    $args = (Get-ClientArgs) + @('shell', 'logcat', '-d', '-s', $TAG_CLIENT)
    (Invoke-Adb -AdbArgs $args) -split "`n" | Where-Object { $_ -match $Pattern } | Select-Object -Last 30
}

function Clear-Logs {
    # 只清**给了序列号**的那台。留空时 adb 会因为「有多台设备」直接报错，
    # 而清日志失败不该把整条命令带崩。
    if ($Server) { Invoke-Adb -Device $Server -AdbArgs @('shell', 'logcat', '-c') | Out-Null }
    if ($Client) { Invoke-Adb -Device $Client -AdbArgs @('shell', 'logcat', '-c') | Out-Null }
}

switch ($Action) {
    'grants' {
        # 无头设备上没法点权限弹窗，全部用 adb 给。
        foreach ($p in @($PKG_SERVER, $PKG_CLIENT)) {
            $dev = if ($p -eq $PKG_SERVER) { $Server } else { $Client }
            foreach ($perm in @('BLUETOOTH_CONNECT', 'BLUETOOTH_SCAN', 'POST_NOTIFICATIONS',
                                'READ_EXTERNAL_STORAGE', 'WRITE_EXTERNAL_STORAGE')) {
                Invoke-Adb -Device $dev -AdbArgs @('shell', "pm grant $p android.permission.$perm") | Out-Null
            }
            Invoke-Adb -Device $dev -AdbArgs @('shell', "appops set $p MANAGE_EXTERNAL_STORAGE allow") | Out-Null
        }
        Write-Host '权限已授予两端。'
    }

    'config' {
        $extra = @()
        if ($Token) { $extra += @('--es', 'token', $Token) }
        if ($Cwd) { $extra += @('--es', 'cwd', $Cwd) }
        if ($Mode -ge 0) { $extra += @('--ei', 'mode', "$Mode") }
        if ($AsRoot -ge 0) { $extra += @('--ei', 'as_root', "$AsRoot") }
        if ($AllowUnpaired -ge 0) { $extra += @('--ei', 'allow_unpaired', "$AllowUnpaired") }
        if ($extra.Count -eq 0) { throw 'config 至少要给一个参数（-Token / -Cwd / -Mode / -AsRoot / -AllowUnpaired）' }
        Send-ServerIntent -Action "bsh.config" -Extra $extra
        Start-Sleep -Milliseconds 800
        Show-ServerLog -Pattern 'adb 配置'
    }

    'start' {
        Send-ServerIntent -Action "bsh.start"
        Start-Sleep -Seconds 2
        Show-ServerLog
    }

    'stop' {
        Send-ServerIntent -Action "bsh.stop"
        Write-Host '已请求停止。'
    }

    'wifi' {
        Send-ServerIntent -Action "bsh.wifi" -Extra @('--ei', 'port', "$WifiPort")
        Start-Sleep -Seconds 2
        Show-ServerLog
    }

    'wifistop' {
        Send-ServerIntent -Action "bsh.wifistop"
        Write-Host 'WiFi 通道已关闭。'
    }

    'status' {
        Clear-Logs
        Send-ServerIntent -Action "bsh.status"
        Start-Sleep -Milliseconds 1200
        Write-Host '=== 执行端 ==='
        Show-ServerLog -Pattern 'BSH_STATUS'
        Send-ClientIntent -Extra @('--es', 'bsh_action', 'report')
        Start-Sleep -Seconds 4
        Write-Host '=== 发送端 ==='
        Show-ClientLog -Pattern 'BSH_STATUS'
    }

    'report' {
        Clear-Logs
        Send-ClientIntent -Extra @('--es', 'bsh_action', 'report')
        Start-Sleep -Seconds 4
        Show-ClientLog -Pattern 'BSH_STATUS'
    }

    'disconnect' {
        Send-ClientIntent -Extra @('--es', 'bsh_action', 'disconnect')
        Write-Host '已请求断开。'
    }

    'list' {
        Clear-Logs
        # 空路径 = 对端的接收目录。**不传这个参数**而不是传空串：
        # `am` 不接受空的 --es 值，传了整条命令会被丢掉。
        $extra = @('--es', 'bsh_action', 'list', '--es', 'bsh_transport', $Transport)
        if ($Remote) { $extra += @('--es', 'bsh_remote', $Remote) }
        if ($Host_) { $extra += @('--es', 'bsh_host', $Host_) }
        if ($Port) { $extra += @('--ei', 'bsh_port', "$Port") }
        if ($Token) { $extra += @('--es', 'bsh_token', $Token) }
        if ($Connect) { $extra += @('--es', 'bsh_connect', $Connect) }
        Send-ClientIntent -Extra $extra
        Start-Sleep -Seconds 6
        Show-ClientLog -Pattern 'BSH_LIST|^\s+[DF]\s|error='
    }

    'push' {
        if (-not $Local) { throw 'push 需要 -Local <本地路径>' }
        Clear-Logs
        $extra = @('--es', 'bsh_transport', $Transport, '--ei', 'bsh_upload', '1',
                   '--es', 'bsh_local', $Local, '--ei', 'bsh_threads', "$Threads")
        if ($Remote) { $extra += @('--es', 'bsh_remote', $Remote) }
        if ($Host_) { $extra += @('--es', 'bsh_host', $Host_) }
        if ($Port) { $extra += @('--ei', 'bsh_port', "$Port") }
        if ($Token) { $extra += @('--es', 'bsh_token', $Token) }
        if ($Connect) { $extra += @('--es', 'bsh_connect', $Connect) }
        Send-ClientIntent -Extra $extra
        Write-Host "已发起上传：$Local（$Transport，$Threads 线程）"
    }

    'pull' {
        if (-not $Remote) { throw 'pull 需要 -Remote <执行端路径>' }
        Clear-Logs
        $extra = @('--es', 'bsh_transport', $Transport, '--ei', 'bsh_upload', '0',
                   '--es', 'bsh_remote', $Remote, '--ei', 'bsh_threads', "$Threads")
        if ($Host_) { $extra += @('--es', 'bsh_host', $Host_) }
        if ($Port) { $extra += @('--ei', 'bsh_port', "$Port") }
        if ($Token) { $extra += @('--es', 'bsh_token', $Token) }
        if ($Connect) { $extra += @('--es', 'bsh_connect', $Connect) }
        Send-ClientIntent -Extra $extra
        Write-Host "已发起下载：$Remote（$Transport）"
    }
}
