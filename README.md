# Bluetooth Shell（蓝牙命令执行）

本仓库包含 MIUIX 安卓发送端、Windows 执行端和安卓执行端。版本由 [Cargo.toml](Cargo.toml) 统一管理，MIUIX 版的版本名带有 -m 后缀。

| 组件 | 源码 | 构建脚本 |
| --- | --- | --- |
| [MIUIX 安卓发送端](README-MIUIX.md) | [android-miuix](android-miuix/) 和 [共享客户端代码](android/app/) | [build-android-miuix.ps1](scripts/build-android-miuix.ps1) |
| [Windows 执行端](docs/WINDOWS.md) | [bshell-server](crates/bshell-server/) | [build.ps1](scripts/build.ps1) |
| [安卓执行端](docs/ANDROID-SERVER.md) | [android/server](android/server/) 和 [bshell-androidd](crates/bshell-androidd/) | [build-android-server.ps1](scripts/build-android-server.ps1) |

请仅在自己拥有或获授权的设备上使用。文档里的蓝牙地址和认证参数均为示例。执行端可以运行系统命令，请使用独立的强认证口令，避免将监听端口暴露到公网。

### 从源码开始

- 先把 [.cargo/config.toml.example](.cargo/config.toml.example) 复制为 .cargo/config.toml，按本机路径设置 MinGW 和 Android NDK。工具链、构建缓存和签名文件均需在本地准备。
- 构建安卓应用时，将自己的标准 Android 调试密钥库放到 android/app/debug.keystore。两个安卓工程均使用此路径。请按实际安装目录向构建脚本传入 -Jdk、-AndroidSdk、-Gradle 和 -GradleHome。
- 安卓执行端可选的 Shizuku 支持需要单独准备 rish 脚本和 DEX，具体文件名见 [安卓控制说明](docs/ADB-CONTROL.md)。[Magisk 模块说明](magisk/README.md) 单独列出。
- 下文保留早期版本的开发和验证记录，具体版本以源码为准。许可与第三方声明见 [LICENSE](LICENSE) 和 [NOTICE.md](NOTICE.md)。

---

用 Rust 写的「蓝牙 Shell」：手机（或其他设备）通过蓝牙把 shell 命令发到 Windows 电脑上执行，
执行结果流式回传。命令走 **蓝牙 RFCOMM / SPP（串口协议）**，与普通的串口调试助手同一个服务类型，
安卓端用标准的 `createRfcommSocketToServiceRecord` 就能连上。

分两个阶段：

| 阶段 | 组件 | 状态 |
| --- | --- | --- |
| 一 | **Windows 执行端**（`bsh-server`）：接收命令、执行、回传输出 | ✅ 已完成并验证 |
| 一 | 桌面参考客户端（`bsh-client`）：TCP / 蓝牙调试用 | ✅ 已完成 |
| 二 | **Android 命令发送端** | ✅ 已实现，APK 可构建并签名 |

---

## 1. 快速开始

### 1.1 构建

本机没有 Visual Studio / MSVC 链接器，且 `crates.io` 的 HTTPS 不可用，所以工程使用
**零第三方依赖 + 便携 MinGW 工具链（w64devkit）** 离线构建。请自行将工具链解压至 `.tools/w64devkit/`。

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
# 在仓库根目录执行
cargo build --release
```

产物：

```
target\x86_64-pc-windows-gnu\release\bsh-server.exe
target\x86_64-pc-windows-gnu\release\bsh-client.exe
```

细节和「换一台机器怎么重建」见 [docs/BUILD.md](docs/BUILD.md)。

### 1.2 先用 TCP 验证一遍（不需要蓝牙、不需要手机）

```powershell
# 终端 A：启动服务器
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe --transport tcp --token EXAMPLE_ONLY_CHANGE_ME

# 终端 B：客户端执行命令
.\target\x86_64-pc-windows-gnu\release\bsh-client.exe --token EXAMPLE_ONLY_CHANGE_ME `
    -c "echo hello" -c "ver" -c "ipconfig /all"
```

不带 `-c` 就是交互模式，一行一条命令。

### 1.3 走蓝牙

```powershell
# 1) 先在 Windows 设置里把手机和电脑配对
# 2) 启动服务器（默认就是蓝牙）
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe

# 想在窗口里盯日志、并且 Ctrl+C 优雅退出（注销 SDP、干净断开），用这个：
scripts\run-server-debug.cmd --timeout-ms 2000

# 3) 自检：确认服务真的被广播、能被按 UUID 查到
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe --bt-self-test
```

`--bt-self-test` 会绑定 RFCOMM 端口、发布 SDP 记录，然后**再查回来**：

```
SDP self test
  local radio     : 02:00:00:00:00:01
  expected channel: 4
  expected service: 00001101-0000-1000-8000-00805f9b34fb
  querying the local SDP database ...
  found: name="Bluetooth Shell" class=- channel=4 comment="Bluetooth shell command execution service"
  RESULT: the service is published and discoverable by UUID.
```

服务器启动时会打印一个**随机 token**，手机端要填一模一样的字符串。

---

## 2. 命令行参考

两个程序都支持 `--help`。常用参数：

### bsh-server（Windows 执行端）

| 参数 | 说明 |
| --- | --- |
| `--transport <bt\|tcp>` | 传输方式，Windows 默认 `bt` |
| `--mode <auto\|exec\|shell>` | `auto`（默认）：**听客户端的**，客户端要哪种就给哪种<br>`exec`：强制一条命令一个进程，**能拿到退出码**<br>`shell`：强制常驻解释器，`cd` / `set` 等状态保留 |
| `--shell <cmd\|powershell\|pwsh\|sh>` | 用哪个解释器，默认 `cmd` |
| `--token <secret>` | 共享密钥；不写就随机生成并打印 |
| `--no-auth` | 关闭认证（危险，仅供测试） |
| `--deny <子串>` | 拒绝包含该子串的命令，可重复 |
| `--deny-preset dangerous` | 额外启用内置的危险命令黑名单 |
| `--encoding <auto\|utf8\|keep\|oem\|cpNNN>` | 输出编码，默认 `auto`（见第 4 节） |
| `--timeout-ms <n>` | 客户端没表态时的默认超时；**0（默认）= 不超时** |
| `--max-timeout-ms <n>` | 超时**硬上限**，连客户端的「不限超时」也会被压到它；0（默认）= 不设限 |
| `--max-concurrent <n>` | 单连接并发命令数，默认 8 |
| `--channel <auto\|1-30>` | 固定 RFCOMM 通道，默认自动分配 |
| `--no-sdp` | 不发布 SDP 记录（客户端就必须知道通道号） |
| `--bt-open` | 不要求对方是已配对设备 |
| `--bt-encrypt` | 要求链路加密 |
| `--bt-self-test` | 自检：发布 SDP 再查回来 |
| `--log <file>` | 同时写日志文件 |
| `--once` | 服务一个连接后退出 |

### bsh-client（参考客户端）

| 参数 | 说明 |
| --- | --- |
| `--addr <host:port>` | TCP 地址，默认 `127.0.0.1:8765` |
| `--token <secret>` | 密钥（也可用环境变量 `BSH_TOKEN`） |
| `-c <命令>` | 执行一条命令后退出，可重复 |
| `--bt-peer <02:00:00:00:00:01>` | 改用蓝牙连接 |
| `--bt-channel <n>` | 直接连指定 RFCOMM 通道，跳过 SDP |
| `--idle-ms <n>` | shell 模式下收集输出的静默时间，默认 400 |

---

## 3. 已验证的内容

自动化测试 **117 项全部通过**（`cargo test --workspace`），其中包括：

* 协议层：全部消息编解码往返、超长帧拒绝、截断/翻转字节不 panic、环境变量数量不能撑爆内存。
* 执行层：真实调用 `cmd.exe` 取退出码、stdout/stderr 分离、工作目录、环境变量、中文输出。
* 进程树：Job Object 终止**孙进程**、句柄关闭自动回收、超时/取消都能杀掉整棵树。
* 会话层（真实 TCP 回环，26 项）：握手、错误 token 拒绝、协议版本不匹配、并发命令按 id 关联、
  超时标记、取消标记、stdin 转发、大输出（>10 万字节）不丢、策略拒绝、断线后命令被清理、
  shell 模式状态保留、静默连接被握手超时踢掉。
* 蓝牙（真机适配器 `02:00:00:00:00:01`）：RFCOMM 绑定成功、SDP 发布成功，
  并且**用独立的 SDP 查询把记录查了回来**（服务名、注释、RFCOMM 通道号全部匹配）。

安卓端（详见 [docs/ANDROID.md](docs/ANDROID.md)）：

* `libbshell_android.so` 交叉编译成功（ELF64 AArch64，导出全部 14 个 JNI 符号）；
  APK 构建成功并通过 `apksigner verify`，包含权限、启动 Activity、原生库。
* **JNI 桥接在真实桌面 JVM 上跑了 27 项断言全过**——手写函数表用到的 13 个下标
  逐个验证（下标写错不是温和报错，而是调到别的 JNI 函数上直接崩）。
* 安卓端 Rust 引擎 16 项主机测试通过。

尚未验证：无（手机 ↔ 电脑的真实蓝牙收发已在 Android 16 平板上跑通，
详见 [docs/ANDROID.md](docs/ANDROID.md) 第 9 节）。

---

## 4. 中文乱码是怎么解决的

这是实测出来的一个坑，值得单独说明。

服务器用 `CREATE_NO_WINDOW` 启动子进程（避免每条命令闪一下黑框）。这种情况下子进程**没有可用的控制台**，
于是 `chcp 65001` 完全失效，`cmd.exe` 会按系统 OEM 代码页（简体中文是 GBK）输出：

```
echo 你好世界   →   c4 e3 ba c3 ca c0 bd e7      # GBK，不是 UTF-8
```

而 PowerShell 的 `[Console]::OutputEncoding=[Text.Encoding]::UTF8` 即使没有控制台也有效。

所以服务器**不依赖子进程的编码**，而是自己转码（`crates/bshell-core/src/encoding.rs`）：

| 模式 | 行为 |
| --- | --- |
| `auto`（默认） | 这一块字节是合法 UTF-8 就原样转发，否则按备用代码页（默认 OEM）解码后再转成 UTF-8 |
| `utf8` | 假定是 UTF-8，原样转发 |
| `keep` | 完全不碰字节，用于传二进制 |
| `oem` / `ansi` / `cp936` … | 始终按指定代码页解码 |

转码器是流式的：跨两次 `read` 被切开的汉字会被缓存到下一次补齐，不会变成 `?`。

---

## 5. 安全

「远程执行任意命令」本身就是高危能力，所以默认设置是偏保守的：

* **默认强制认证**：不指定 `--token` 就随机生成一个并打印，客户端必须完全一致；
  比较用常量时间算法，避免时序泄露。
* **默认要求已配对的蓝牙设备**（`SO_BTH_AUTHENTICATE`），可用 `--bt-open` 关掉（不建议）。
* **超时/断线/取消都会杀掉整棵进程树**（Windows Job Object），不会留下野进程。
* `--deny` / `--deny-preset dangerous` 提供一层护栏：**注意这只是防手滑，不是安全边界**，
  它做的是大小写不敏感的子串匹配，很容易绕过，也会误伤（`echo shutdown` 同样会被拒）。
* 所有命令都会写进日志，可用 `--log` 落盘。

真正的安全边界是：**谁会配对这台电脑 + token 是否泄露**。

---

## 6. 目录结构

```
crates/
  bshell-proto/     线协议：分帧 + 消息编解码（零依赖，安卓端直接复用）
  bshell-core/      执行引擎：进程/作业对象/编码/策略/日志/会话处理/TCP 辅助
    src/win/bt.rs   Windows 蓝牙 RFCOMM：监听、SDP 发布、SDP 查询、连接
  bshell-server/    Windows 执行端二进制
  bshell-client/    参考客户端（TCP + 蓝牙），用于本机验证和排障
  bshell-android/   安卓端 Rust 核心：客户端状态机 + C ABI + 手写 JNI 桥
android/            安卓工程（Gradle + Kotlin 界面 + 蓝牙收发）
tools/jni-host-test 把 JNI 桥加载进桌面 JVM 的验证程序
scripts/            build.ps1 / run-server.ps1 / build-android.ps1 / test-jni-host.ps1
docs/
  PROTOCOL.md       线协议规范（写安卓端要看这个）
  WINDOWS.md        Windows 端使用、配对、排障
  ANDROID.md        安卓端架构、工具链、构建与验证
  BUILD.md          离线工具链与构建
  VERSIONING.md     版本号规则、产物位置、发版流程
APK/                发布出来的 APK：bsh-android-<版本>.apk（旧版在 APK/old/）
win-server/         发布出来的 Windows 产物：bsh-server-<版本>.exe、bsh-client-<版本>.exe（旧版在 old/）
.tools/             w64devkit、Android SDK/NDK、Gradle、两个 FFI 探针
```

---

## 8. 发版与产物

版本号只写在 `Cargo.toml` 的 `[workspace.package] version` 里，Windows 端和安卓端
都从它读，保证同一版本的两端对得上。规则（x 大版本 / y 中版本 / z 修复版本）和
细节见 [docs/VERSIONING.md](docs/VERSIONING.md)。

```powershell
# 发一个版本：加一次版本号，两端一起构建并发布
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump major
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump minor

# 只构建某一端（默认不改版本号）
.\scripts\build.ps1
.\scripts\build-android.ps1
```

产物（目录顶层只留当前版本，旧版自动挪进 `old\`）：

```
APK\bsh-android-1.0.2.apk
win-server\bsh-server-1.0.2.exe
win-server\bsh-client-1.0.2.exe
```

---

## 9. 安卓端

```powershell
# 构建 APK（脚本会先编 Rust 再跑 Gradle），产物在 APK\
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build-android.ps1

# 验证 JNI 桥（不需要手机，在桌面 JVM 上跑）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-jni-host.ps1

# 装到手机（先开 USB 调试）
.\.tools\android-sdk\platform-tools\adb.exe install -r APK\bsh-android-1.0.2.apk
```

手机端流程：先在系统设置里和电脑**配对** → 打开 App → 选那台电脑 → 填入
`bsh-server` 启动横幅里的 token → Connect → 输命令 → 看输出。
勾上「常驻 shell」就是用常驻解释器（`cd` 等状态保留，但没有逐条退出码）。

MIUIX 版（`android-miuix`）在终端功能键区提供 Codex 快捷入口。
它调用连接设备 PATH 中已有的 `codex`，项目目录留空时沿用当前 shell 目录。
模型、沙箱和审批配置继续使用远端 Codex 配置，应用不保存或转发 Codex 凭据。

界面**默认简体中文**（`values/strings.xml`），英文在 `values-en/`，
所以不用把手机语言改成中文。详见 [docs/ANDROID.md](docs/ANDROID.md) 第 7、8 节。

---

## 9. 已知限制

* ~~手机 ↔ 电脑的真实蓝牙收发没有实测~~ —— **已在 Android 16 平板上跑通**：
  连接、握手、token 认证（对/错两种）、exec 执行、常驻 shell 状态保留、
  超时杀进程树、取消，全部在真机蓝牙上验证通过。详见
  [docs/ANDROID.md](docs/ANDROID.md) 第 9 节。
* 安卓端只编了 `arm64-v8a`。
* MIUIX 版的 Codex 入口要求远端已安装并登录 Codex。exec 连接会为启动交互式
  Codex 临时重连为常驻 shell，重连失败或远端仍授予 exec 时会在界面显示错误。
* Android 界面只有 exec 和 shell 两种模式的开关，没有做完整的终端模拟
  （没有方向键、Tab 补全、终端尺寸协商）。
* 常驻 shell 模式没有逐条命令的超时（一个会话只有一个进程），
  界面上会把超时输入框禁用并说明原因。
