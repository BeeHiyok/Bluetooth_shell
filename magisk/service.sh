#!/system/bin/sh
# 开机后把执行端的前台服务拉起来。
#
# 为什么不直接在模块里跑一个原生守护进程：**安卓不支持 AF_BTH socket**，
# RFCOMM 服务端只有 Java 的 BluetoothServerSocket 能用，所以执行端必须是
# Android 应用 + 前台服务，而不是一个原生的 root 进程。
#
# 这个脚本的作用就是绕开「应用不能自己从后台启动前台服务」的限制：
# init 以 root 身份 start 服务，系统不会拦。

MODDIR=${0%/*}

# 等系统服务就绪，否则 am 会失败。
until [ "$(getprop sys.boot_completed)" = "1" ]; do
    sleep 2
done
sleep 8

PKG=com.bshell.server
COMPONENT=$PKG/.ServerService
ACTION=com.bshell.server.START

# 模块装完第一次开机时，priv-app 可能还在扫描，重试几次。
for i in 1 2 3 4 5 6 7 8 9 10; do
    if pm path "$PKG" >/dev/null 2>&1; then
        break
    fi
    sleep 3
done

if ! pm path "$PKG" >/dev/null 2>&1; then
    log -t bsh-server "priv-app 未安装，跳过自启"
    exit 0
fi

# 系统应用默认就有权限，这里再兜一遍，免得某些 ROM 策略不同。
pm grant "$PKG" android.permission.BLUETOOTH_CONNECT 2>/dev/null
pm grant "$PKG" android.permission.BLUETOOTH_SCAN 2>/dev/null
pm grant "$PKG" android.permission.POST_NOTIFICATIONS 2>/dev/null

# 免电池优化：root 可以直接加白名单，省得用户手动点。
dumpsys deviceidle whitelist +"$PKG" >/dev/null 2>&1

am start-foreground-service -n "$COMPONENT" -a "$ACTION" >/dev/null 2>&1
log -t bsh-server "已请求启动执行端服务"
