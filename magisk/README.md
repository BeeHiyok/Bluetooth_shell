# Bluetooth Shell 执行端 —— Magisk 模块

把安卓执行端装成**系统应用**，解决三件事：权限不用弹窗、开机自启、不容易被系统杀掉。

> 先看 [docs/ANDROID-SERVER.md](../docs/ANDROID-SERVER.md)。
> 不装模块也能用（普通 APK + 前台服务），模块只是把保活做得更彻底。

## 为什么是「应用 + 模块」而不是「纯原生守护进程」

安卓**不支持 `AF_BTH` socket**（那是 Windows / BlueZ 的东西）。安卓的蓝牙是用户态实现，
RFCOMM 服务端只有 Java 的 `BluetoothServerSocket` 能用，拿不到 fd 交给原生进程。
所以执行端必须是 Android 应用；协议和命令执行那部分仍然是 Rust（`bshell-androidd`）。

模块负责的只是**保活和权限**，不参与通信。

## 打包

```powershell
# 1) 先在仓库根目录构建（会把 APK 发布到 APK\）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump none

# 2) 把服务端 APK 拷进来并改名
Copy-Item .\APK\bsh-server-android-1.0.2.apk .\magisk\bsh-server.apk -Force

# 3) 压成模块 zip（Magisk 要求 zip 根目录就是模块文件）
Compress-Archive -Path .\magisk\* -DestinationPath .\bsh-server-module-1.0.2.zip -Force
```

> 注意：`Compress-Archive` 打出来的 zip 里，文件直接位于根目录，
> 这正是 Magisk 需要的结构（不能有外层文件夹）。

## 安装

1. 把 zip 传到平板
2. Magisk App → 模块 → 从本地安装 → 选这个 zip
3. 重启

重启后应该能看到常驻通知「蓝牙 Shell 执行端正在运行」。

## 装完检查

```bash
# 模块在不在
ls /data/adb/modules/bshell-android-server

# priv-app 装上了没
pm path com.bshell.server

# 权限
dumpsys package com.bshell.server | grep -A2 'runtime permissions'

# 服务有没有被 service.sh 拉起来
logcat -d -s bsh-server | tail
```

## 卸载

Magisk 里移除模块后重启，`/system/priv-app` 会随 overlay 一起消失。
但 `pm` 数据库里可能还留着记录，彻底清掉：

```bash
adb shell pm uninstall com.bshell.server
```

## 保活到底靠哪几层

按重要性排序：

| 手段 | 谁提供 | 说明 |
| --- | --- | --- |
| 前台服务 + 常驻通知 | 应用 | 最主要的一道防线 |
| `stopWithTask=false` | 应用 | 从最近任务划掉也不停 |
| `START_STICKY` | 应用 | 被杀后系统尝试拉起 |
| `PARTIAL_WAKE_LOCK` | 应用 | 防止息屏后 CPU 睡死断开蓝牙 |
| 免电池优化白名单 | 应用 / 模块 | 不被 Doze 掐掉 |
| **priv-app 系统应用** | **模块** | 权限默认授予，用户无法强行停止 |
| **开机 `service.sh` 拉起** | **模块** | 绕开「后台不能启动前台服务」的限制 |
| 国产 ROM 的「允许自启动」 | 用户手动 | **没有 API 能做**，只能让用户在系统设置里开 |

最后一条要特别提醒用户：小米 / 华为 / OPPO / vivo 这类 ROM 有自己的后台管理，
必须在「设置 → 电池 → 应用启动管理」里手动允许，否则以上全部白搭。
应用界面里有「申请免电池优化」按钮，但那只能解决 AOSP 的 Doze。
