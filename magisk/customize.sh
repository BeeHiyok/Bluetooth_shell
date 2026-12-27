#!/system/bin/sh
# Magisk 安装脚本：把执行端 APK 放进 /system/priv-app。
#
# 做成 priv-app 的好处：
#   * 权限默认授予，不用在平板上点授权弹窗（尤其是 Android 12+ 的蓝牙权限）
#   * 系统应用的身份让系统更不愿意回收它
#   * 用户无法在设置里「强行停止」掉它
#
# 卸载模块后 /system 会被恢复（Magisk 的 overlay），但已安装的 priv-app 数据
# 会留在 /data 里。要彻底清掉，卸载模块重启后再执行：
#   adb shell pm uninstall com.bshell.server

SKIPUNZIP=0

ui_print "- Bluetooth Shell 执行端"
ui_print "- 目标: $(getprop ro.product.cpu.abi)"

if [ "$ARCH" != "arm64" ]; then
    ui_print "! 这个模块只打包了 arm64-v8a"
    ui_print "! 当前设备是 $ARCH，请自行替换 APK 后重试"
    abort "  架构不匹配"
fi

APK="$MODPATH/bsh-server.apk"
if [ ! -f "$APK" ]; then
    ui_print "! 模块根目录里没有 bsh-server.apk"
    ui_print "! 请把编译好的 APK 重命名成 bsh-server.apk 放进模块 zip 里"
    abort "  缺少 APK"
fi

ui_print "- 安装到 /system/priv-app/BluetoothShellServer/"
mkdir -p "$MODPATH/system/priv-app/BluetoothShellServer"
cp -f "$APK" "$MODPATH/system/priv-app/BluetoothShellServer/bsh-server.apk"
set_perm "$MODPATH/system/priv-app/BluetoothShellServer/bsh-server.apk" 0 0 0644
set_perm_recursive "$MODPATH/system/priv-app/BluetoothShellServer" 0 0 0755 0644

ui_print "- 工作目录 /data/local/tmp 已由系统提供"
ui_print "- 装完重启，执行端会随开机自启"
ui_print "- 打开「蓝牙 Shell 执行端」可以改 token、切 root、看日志"
