# 安卓执行端（蓝牙命令执行器）

让安卓设备当**被执行的那一端**：别的设备通过蓝牙连上来，在它上面跑命令。

发送端是 [`ANDROID.md`](ANDROID.md) 里那个 App；Windows 端见 [`WINDOWS.md`](WINDOWS.md)。

## 1. 为什么是「应用」而不是原生守护进程

安卓**不支持 `AF_BTH` socket**——那是 Windows / BlueZ 的东西。安卓的蓝牙跑在用户态
（BlueDroid / Gabeldorsche），RFCOMM 服务端只有 Java 的 `BluetoothServerSocket` 一个入口，
而且拿不到 fd 交给原生进程。

所以：

```
Kotlin（App）  ——  BluetoothServerSocket 监听、SDP 注册、前台服务保活
   ↕  JNI 字节泵
Rust（bshell-androidd）  ——  协议会话、命令执行、超时、进程树终止
   ↕
bshell-core  ——  和 Windows 服务端**同一份**会话引擎
```

Rust 侧给 `bshell_core::serve` 接了一对内存管道，Kotlin 在 socket 和管道之间搬字节。
好处是认证、并发、超时、取消、输出转码这些逻辑一行都不用重写。

## 2. 快速开始

```powershell
# 构建（会一起产出发送端和执行端两个 APK）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump none

# 装执行端
adb install -r APK\bsh-server-android-<版本>.apk
```

打开「蓝牙命令执行器」：

1. 填 **token**（留空 = 不校验；生产环境别留空）
2. 要 root 就勾上「用 root 执行（su）」，点「**检测 root**」——
   KernelSU / Magisk 会弹授权框，**在平板上点允许**
3. 点「**启动执行端**」
4. 点「**申请免电池优化**」（保活必做）

然后从另一端连过来：

```powershell
# Windows 客户端
.\win-server\bsh-client-<版本>.exe --bt-peer <平板蓝牙地址> --token <token> -c "id; getprop ro.product.model"
```

## 3. root 支持

勾上「用 root 执行」后：

* **exec 模式**：`su -c <命令>`
* **shell 模式**：裸 `su`（读 stdin 的 root shell）——**不能加 `-s`**，
  KernelSU 会把 `-s` 当成它自己的选项直接报 `Argument to option 's' missing`

`su` 路径会自动探测：先试 PATH 里的 `su`，再依次试
`/system/bin/su`、`/debug_ramdisk/su`、`/system/xbin/su`、`/sbin/su`、`/data/adb/ap/bin/su`。

### 非 root 模式能干什么

命令以**应用的 UID** 跑（`untrusted_app`），受 Android 沙箱限制：
读不到 `/data/data` 里的别的应用、也改不了系统。适合测试连通性，
真要干活得开 root。

## 4. 超时：为什么必须让 root 侧自己执行

这是这个项目里最绕的一个坑，记下来免得以后又踩。

**现象**：root 模式下带超时的命令，客户端要等满整条命令的时长才收到回复
（`sleep 20` + `--timeout-ms 1500` → 实际等了 22 秒）。

**原因链**：

1. 命令跑在 uid 0，而 App 是 `untrusted_app`——内核的 CAP_KILL 检查会
   **直接拒绝** `kill()`，App 根本杀不动它。
2. 那就「借第二个 `su` 去杀」——但 **KernelSU 会把同一个 App 的 su 调用串行化**，
   第二个 su 要排队到当前 root 会话结束才轮到（实测正好卡在 20 秒）。
3. 遍历 `/proc` 找后代进程也不行：安卓的 `hidepid` 让 App 看不到别的进程。

**解法**：让 **root 侧自己**到点自杀，App 完全不参与：

```sh
exec timeout -s KILL <秒> sh -c "$(printf '%s' <base64> | base64 -d)"
```

* `timeout` 是 toybox 自带的（`/system/bin/timeout`），任何安卓都有
* 命令行用 **base64** 传进去：用户命令里可能有引号、`$`、换行，
  直接往 `sh -c "..."` 里拼会被解析坏；base64 的字符集在 shell 里是安全的
* 秒数**向上取整**：`timeout` 各家实现认不认小数不一致，取整就不会因为
  传了它不认的格式导致整个命令都不执行。代价是最多晚 1 秒触发

这套只在 root 模式打开（`ShellProgram::root_side_timeout`）。
非 root 模式下进程组 kill 是有效的，走原来的看门狗就行。

**真机实测**：

```
$ bsh-client --bt-peer ... --timeout-ms 1500 -c "sleep 20 && echo SHOULD-NOT-APPEAR"
[exit 137 (timed-out)]   耗时 3.6s      ← 修复前是 22s
```

正常命令不受影响，退出码照常透传：

```
$ bsh-client --bt-peer ... --timeout-ms 5000 -c "echo NORMAL-OK; exit 7"
NORMAL-OK
[exit 7]
```

### 另一个坑：退出码

Unix 上被信号杀掉时 `ExitStatus::code()` 返回 `None`。原来会报成 `-1`，
客户端显示得像「正常结束 0」。现在按 shell 惯例报 **128 + 信号号**
（SIGKILL → 137）。

### 取消（客户端主动中止）

和超时是同一个 CAP_KILL 限制，但解决方式不同——取消没法预先包装，
只能等客户端发 `CANCEL` 之后再杀。

原来这里会卡住：`terminate()` 里那次「借 su 去杀」用的是 `status()`，
**会一直等它跑完**；而 KernelSU 会把同一个 App 的 su 调用排在当前 root 会话后面，
于是看门狗线程自己卡了 18 秒，连「到点强制上报」都没机会执行。

现在改成：

1. `escalated_kill()` 用 `spawn()` 发出去就返回，另起线程回收（不留僵尸进程）
2. 看门狗杀完只等 `KILL_GRACE`（600ms），到点还没结束就**强制标记结束**，
   跳过「等管道读完」——安卓上 root 子进程的孙子会攥着管道写端，等下去没意义

**真机实测**：

```
$ bsh-client --bt-peer ... --cancel-after-ms 3000 -c "sleep 120 && echo NOPE"
[cancelling after 3000 ms]
[exit 137 (killed)]          耗时 3.8s     ← 修复前会一直等到命令自己结束
残留 sleep 120 进程数: 0
```

超时同样：`--timeout-ms 1500` 跑 `sleep 120` → 2.7 秒返回、0 残留。
非 root 模式走进程组 kill，更快（1.8 秒）。

> 客户端加了 `--cancel-after-ms <n>` 来验证这条路径，脚本里也用得上。

## 5. 保活

执行端是个**前台服务**。系统想回收时会优先挑没有前台服务的进程，所以这是最主要的一道防线。

| 手段 | 说明 |
| --- | --- |
| 前台服务 + 常驻通知 | 最主要的一道防线 |
| `stopWithTask=false` | 从最近任务里划掉界面也不停服务 |
| `START_STICKY` | 被杀了系统会尝试重新拉起 |
| `PARTIAL_WAKE_LOCK` | 防止息屏后 CPU 睡死、蓝牙连接断掉 |
| 免电池优化白名单 | 不被 Doze 掐掉，界面上有按钮申请 |
| 开机自启 | `BootReceiver`（只在用户上次是「已启动」时才拉起） |

**国产 ROM 还需要手动允许自启动**（设置 → 电池 → 应用启动管理）。
这一步没有 API 能做，只能提示用户。

要更彻底就用 Magisk 模块把它装成 priv-app，见 [`magisk/`](../magisk/)。

## 6. 权限

| 权限 | 用途 |
| --- | --- |
| `BLUETOOTH_CONNECT` | Android 12+ 必需，没有它 `listenUsingRfcommWithServiceRecord` 直接抛 SecurityException |
| `BLUETOOTH_SCAN` | 同上（声明了 `neverForLocation`） |
| `FOREGROUND_SERVICE` + `..._CONNECTED_DEVICE` | Android 14 起前台服务必须声明类型 |
| `POST_NOTIFICATIONS` | 常驻通知要显示 |
| `WAKE_LOCK` | 保活 |
| `RECEIVE_BOOT_COMPLETED` | 开机自启 |
| `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` | 申请免电池优化 |

前三个是**运行时权限**，首次启动时申请；用 adb 装完可以直接授予：

```bash
adb shell pm grant com.bshell.server android.permission.BLUETOOTH_CONNECT
adb shell pm grant com.bshell.server android.permission.BLUETOOTH_SCAN
adb shell pm grant com.bshell.server android.permission.POST_NOTIFICATIONS
```

## 7. 排障

**服务启动了但日志里没有「正在监听」**
→ 十有八九是没给 `BLUETOOTH_CONNECT` 权限。

**连不上，`WSAECONNREFUSED` / 找不到服务**
→ 平板上的执行端没启动，或者 SDP 记录没注册。确认日志里有
`正在监听（服务名 "Bluetooth Command Server"，UUID 00001101-...）`。

**root 检测失败**
→ KernelSU / Magisk 的授权框没点允许。授予之后重启执行端再检测一次。

**超时不准时**
→ 确认勾了「用 root 执行」。非 root 模式走的是进程组 kill，Android 的
沙箱下一般够用；root 模式走 `timeout` 包装，最多晚 1 秒。

**日志在哪**
```bash
# Kotlin 侧（服务、连接、会话统计）
adb logcat -s BshServer
# Rust 侧（协议会话、每条命令的 exec/exit）
adb shell run-as com.bshell.server cat files/bsh-server.log
```
