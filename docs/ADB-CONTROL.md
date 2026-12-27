# 用 adb 控制执行端和发送端

无头设备（电视盒子、车机、开发板）重启之后**没人能去点界面**。这份文档列出
全部 adb 命令，配置、启动、传文件、查状态都能纯命令行完成。

两端的输出都打在 logcat 上，标签固定：

| 端 | 包名 | logcat 标签 |
|---|---|---|
| 执行端 | `com.bshell.server` | `BshServer` |
| 发送端 | `com.bshell.sender` | `BshClient` |

脚本按 `BSH_STATUS` / `BSH_LIST` 这两个前缀 grep 就能拿到结构化的结果。

---

## 执行端

### 改配置（不碰屏幕）

```bash
adb shell am start-foreground-service \
  -a com.bshell.server.CONFIG \
  -n com.bshell.server/.ServerService \
  --es token EXAMPLE_ONLY_CHANGE_ME \
  --es cwd /sdcard/Download \
  --ei mode 0 \
  --ei as_root 0
```

**只改你传了的字段**，没传的保持原样。全量覆盖的话，一条 `--es token x`
就会把工作目录、模式全冲成默认值——那是个很难查的坑。

| 参数 | 类型 | 含义 |
|---|---|---|
| `token` | 字符串 | 连接令牌，留空 = 不校验 |
| `cwd` | 字符串 | 工作目录 |
| `mode` | 整数 | 0 = auto，1 = exec，2 = shell |
| `as_root` | 整数 | 1 = 用 su 执行 |
| `su_path` | 字符串 | su 的路径 |
| `allow_unpaired` | 整数 | 1 = 允许未配对接入（无头设备必开） |

改完**下次连接生效**，不用重启服务。

### 启动 / 停止

```bash
# 启动蓝牙监听（前台服务 + 唤醒锁 + 保活）
adb shell am start-foreground-service \
  -a com.bshell.server.START -n com.bshell.server/.ServerService

# 停止
adb shell am start-foreground-service \
  -a com.bshell.server.STOP -n com.bshell.server/.ServerService
```

### WiFi 文件通道

```bash
# 开（端口传 0 让系统挑）
adb shell am start-foreground-service \
  -a com.bshell.server.WIFI_START \
  -n com.bshell.server/.ServerService --ei wifi_port 8899

# 关
adb shell am start-foreground-service \
  -a com.bshell.server.WIFI_STOP -n com.bshell.server/.ServerService
```

WiFi 通道和蓝牙**互相独立**，可以只开一个、也可以都开。

### 查状态

```bash
adb shell am start-foreground-service \
  -a com.bshell.server.STATUS -n com.bshell.server/.ServerService
adb shell logcat -d -s BshServer | grep BSH_STATUS
```

输出形如：

```
BSH_STATUS running=0 bt=1 wifi_port=8899 wifi_clients=0 token_len=12 mode=0 as_root=0 cwd=/sdcard/Download core=1.32.1
```

| 字段 | 含义 |
|---|---|
| `running` | 蓝牙 accept 循环在不在跑 |
| `bt` | 蓝牙监听套接字是否已建立 |
| `wifi_port` | WiFi 端口，0 = 没开 |
| `wifi_clients` | 当前活着的 WiFi 连接数 |
| `token_len` | 令牌长度（**不打印令牌本身**，日志会被人看到） |
| `mode` / `as_root` / `cwd` | 当前配置 |
| `core` | 执行核（Rust 部分）版本 |

---

## 发送端

发送端的入口是 Activity 的 extras。所有动作都从同一条 `am start` 进。

```bash
adb shell am start -n com.bshell.sender/.MainActivity [extras]
```

### 通用参数

| 参数 | 类型 | 含义 |
|---|---|---|
| `bsh_action` | 字符串 | `list` / `report` / `disconnect`；不给就是「传文件」 |
| `bsh_transport` | 字符串 | `auto` / `bt` / `wifi` — **传输方式自选** |
| `bsh_connect` | 字符串 | 先按这个 MAC 连蓝牙，再干活 |
| `bsh_host` | 字符串 | 执行端 IP（WiFi 用） |
| `bsh_port` | 整数 | 执行端端口（默认 8899） |
| `bsh_token` | 字符串 | 令牌 |
| `bsh_local` | 字符串 | 本地路径 |
| `bsh_remote` | 字符串 | 远端路径；`list` 时是「列哪个目录」 |
| `bsh_upload` | 整数 | 1 = 上传（默认），0 = 下载 |
| `bsh_threads` | 整数 | WiFi 并行线程数 1~64 |

### 传文件

```bash
# 蓝牙上传（先连再传）
adb shell am start -n com.bshell.sender/.MainActivity \
  --es bsh_transport bt \
  --es bsh_connect 02:00:00:00:00:01 \
  --es bsh_token EXAMPLE_ONLY_CHANGE_ME \
  --es bsh_local /sdcard/Download/a.apk

# WiFi 上传，16 线程
adb shell am start -n com.bshell.sender/.MainActivity \
  --es bsh_transport wifi \
  --es bsh_host 192.168.1.5 --ei bsh_port 8899 \
  --es bsh_token EXAMPLE_ONLY_CHANGE_ME \
  --es bsh_local /sdcard/Download/a.apk \
  --es bsh_remote 改个名字.apk \
  --ei bsh_threads 16

# WiFi 下载
adb shell am start -n com.bshell.sender/.MainActivity \
  --es bsh_transport wifi \
  --es bsh_host 192.168.1.5 --es bsh_token EXAMPLE_ONLY_CHANGE_ME \
  --es bsh_remote /sdcard/Download/BluetoothShell/x.bin \
  --ei bsh_upload 0
```

`bsh_remote` 留空 = **用文件自己的名字**（上传时的默认行为）。

### 列目录

```bash
adb shell am start -n com.bshell.sender/.MainActivity \
  --es bsh_action list --es bsh_transport wifi \
  --es bsh_host 192.168.1.5 --es bsh_token EXAMPLE_ONLY_CHANGE_ME \
  --es bsh_remote /sdcard/Download

adb shell logcat -d -s BshClient | grep -A20 BSH_LIST
```

每行三个 TAB 分隔的字段：`类型(D/F)`、名字、大小、修改时间。

### 查状态

```bash
adb shell am start -n com.bshell.sender/.MainActivity --es bsh_action report
adb shell logcat -d -s BshClient | grep BSH_STATUS
```

### 断开

```bash
adb shell am start -n com.bshell.sender/.MainActivity --es bsh_action disconnect
```

---

## 典型场景：无头设备重启后自动恢复

执行端有开机自启（上次是「已启动」状态时才会拉起）。重启后补一条配置和一个
WiFi 通道即可，**不需要任何屏幕操作**：

```bash
adb wait-for-device
adb shell am start-foreground-service \
  -a com.bshell.server.CONFIG -n com.bshell.server/.ServerService \
  --es token EXAMPLE_ONLY_CHANGE_ME --es cwd /sdcard/Download --ei allow_unpaired 1
adb shell am start-foreground-service \
  -a com.bshell.server.WIFI_START -n com.bshell.server/.ServerService \
  --ei wifi_port 8899
adb shell am start-foreground-service \
  -a com.bshell.server.STATUS -n com.bshell.server/.ServerService
adb shell logcat -d -s BshServer | grep BSH_STATUS
```

## 权限

执行端要能收文件到公共目录，先给「所有文件访问」：

```bash
adb shell appops set com.bshell.server MANAGE_EXTERNAL_STORAGE allow
adb shell pm grant com.bshell.server android.permission.BLUETOOTH_CONNECT
adb shell pm grant com.bshell.server android.permission.BLUETOOTH_SCAN
adb shell pm grant com.bshell.server android.permission.POST_NOTIFICATIONS
```

发送端同理，包名换成 `com.bshell.sender`。

---

## 调试约定：临时文件放哪

跑测试、截屏、推样例文件一律用这个目录，**不要往 `/sdcard` 根目录丢**：

```
/sdcard/Download/BluetoothShell/temp/
```

它和执行端的接收目录在同一层，用户一眼能看出是临时东西，也好整个删掉。

---

## ⚠️ 一个必须知道的坑：连发命令要强停

发送端 Activity **已经在前台**时，再发一条 `am start`，系统会打印：

```
Warning: Activity not started, intent has been delivered to currently running top-most instance.
```

然后新意图**不一定能重新触发动作**——表现为「命令发出去了但什么都没发生」，
而且没有报错，极难查。

`scripts/bsh-adb.ps1` 已经处理了：它在发客户端命令前先 `am force-stop`，
代价不到一秒，换来的是每条命令确实执行。

手动敲命令时也要记得：

```bash
adb shell am force-stop com.bshell.sender
adb shell am start -n com.bshell.sender/.MainActivity --es bsh_action list ...
```

执行端不受影响——它是 Service，`am start-foreground-service` 每次都走
`onStartCommand`，不会漏。
---

## Shizuku

借 Shizuku 拿到 **shell 权限，不需要 root**。它靠 adb 或 root 起一个常驻进程，
那个进程持有权限，App 通过 binder 请它代劳。

### 集成方式（**不用猜**）

依赖是官方的 `dev.rikka.shizuku:api` + `:provider`（版本写死在
`android/server/build.gradle.kts`）。**首次构建要联网**把依赖拉进 Gradle 缓存
（缓存就在工作区 `.tools/gradle-home` 里），拉过一次之后离线构建照常能过。

清单里那个 Provider **必须由 App 自己声明**（库只提供实现，不塞组件）：

```xml
<provider
    android:name="rikka.shizuku.ShizukuProvider"
    android:authorities="${applicationId}.shizuku"
    android:enabled="true"
    android:exported="true"
    android:multiprocess="false"
    android:permission="android.permission.INTERACT_ACROSS_USERS_FULL" />
```

流程是**反向**的：Shizuku 管理器来调用我们的 Provider，把 binder 交进来。
所以是「装 Shizuku → 启动它 → 打开本 App → 就认到了」。

### 查状态

```bash
adb shell am broadcast -a bsh.shizuku -n com.bshell.server/.CmdReceiver
adb shell logcat -d -s BshServer | grep BSH_SHIZUKU
```

```
BSH_SHIZUKU ready=1 perm=0 ver=13 context=u:r:ksu:s0
```

| 字段 | 含义 |
|---|---|
| `ready` | binder 收到没有（0 = Shizuku 没装 / 没启动） |
| `perm` | 权限给了没有 |
| `ver` | Shizuku 服务版本，-1 = 没连上 |
| `context` | SELinux 上下文；`u:r:shell:s0` = shell 身份，`u:r:ksu:s0` / `u:r:magisk:s0` = root 身份 |

### 启动 Shizuku 服务端（测试用）

Shizuku 界面里「通过连接电脑启动」会给出确切命令，服务端二进制就在 APK 的
lib 目录里：

```bash
SO=$(adb shell "ls /data/app/*/moe.shizuku.privileged.api*/lib/arm64/libshizuku.so" | tr -d '\r')
adb shell "nohup $SO >/dev/null 2>&1 &"
adb shell ps -A | grep shizuku_server
```

设备有 root 时它会**自己提权成 root**；没 root 时就是 `shell`。
### 怎么用（执行端）

1. 装 Shizuku（[GitHub Releases](https://github.com/RikkaApps/Shizuku/releases)）并**启动它**
   —— 有 root 的设备可以直接用 root 启动，没有的话按它界面的指引走一次 adb
2. 打开执行端，授权蓝牙/存储权限
3. 在 Shizuku 那一行点「申请 Shizuku 权限」，在弹出的框里允许
4. 勾上「**用 Shizuku 执行（免 root）**」
5. 下次连接起，所有命令都以 `shell` 身份执行；有 root 的设备上 Shizuku
   通常直接提到 `root`

命令行也能开关（无头设备用得上）：

```bash
adb shell am broadcast -a bsh.config -n com.bshell.server/.CmdReceiver -ei use_shizuku 1
```

### rish 是怎么打进来的（**这段别删，坑很深**）

Shizuku 自带的 `rish` 脚本能把命令转交给它的常驻进程执行。安卓上要跑它，
**放哪儿是个大问题**：

| 位置 | 结果 |
|---|---|
| App 私有目录 `/data/data/<pkg>/files/` | ✗ SELinux 禁止 App 执行这里 |
| `/data/local/tmp/` | ✗ 同样被 SELinux 拒（`can't execute: Permission denied`） |
| **APK 的 `lib/<abi>/`** | ✓ **唯一**既能被 App 执行、又只读的地方 |

Termux 也是靠 lib 目录绕过去的。代价是那里的文件**必须叫 `lib*.so`**，所以：

- `rish` 脚本 → `jniLibs/arm64-v8a/librish.so`
- `rish_shizuku.dex` → `jniLibs/arm64-v8a/librishdex.so`
- 脚本里引用 dex 的那一行跟着改成 `librishdex.so`（**这是唯一的一处改动**）

配套的构建配置（少一个都不行）：

- `android:extractNativeLibs="true"` + `jniLibs.useLegacyPackaging = true`
  —— 默认是把 `.so` 留在 APK 里 mmap 加载的，那样 lib 目录里根本没有文件
- `jniLibs.keepDebugSymbols` 里加上这两个
  —— 它们是脚本和 dex，不是 ELF，**被 strip 一下就废了**

顺带解决了一个麻烦：Android 14+ 要求 `app_process` 加载的 dex **不可写**，
而 lib 目录天生只读，不用再自己 `chmod 400`。

### 实测结果（小米13 / Android 16）

```
exec  模式: id → uid=0(root) ... context=u:r:ksu:s0     [exit 0]
shell 模式: tty → /dev/pts/3     TERM=xterm-256color    ← 真终端 ✓
            cd 保留、提示符正常、中文输出正常
```

三种模式（exec / 常驻 shell / PTY）**都可用**。有 root 的设备上 Shizuku 会自己提到
root；没有 root 时是 `shell`，同样能读 `/data/local/tmp` 这类应用够不着的地方。