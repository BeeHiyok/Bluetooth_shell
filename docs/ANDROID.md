# Android 命令发送端

第二阶段：手机通过蓝牙 RFCOMM 把 shell 命令发到运行 `bsh-server` 的 Windows 电脑。

## 1. 架构

安卓没有能从 Rust 直接调用的原生 RFCOMM API，所以职责这样划分：

```
┌─────────────────────────── Android APK ───────────────────────────┐
│  MainActivity.kt        界面：设备列表 / token / 命令 / 输出         │
│  BluetoothShellLink.kt  拥有 BluetoothSocket，收发原始字节           │
│  EventCodec.kt          解析 Rust 返回的事件批次                     │
│  BshNative.kt           external fun 声明（JNI）                     │
│                              ▲   ▼                                   │
│  libbshell_android.so   Rust：协议编解码 + 客户端状态机              │
│    crates/bshell-proto      线协议（与 Windows 端完全共用）           │
│    crates/bshell-android    engine + C ABI + JNI 桥                  │
└───────────────────────────────────────────────────────────────────┘
```

数据流：

```
socket.inputStream.read()  →  nativeFeed(bytes)
nativePoll()               →  事件（输出/退出码/错误）  →  界面
nativeTakeOut()            →  socket.outputStream.write()
```

**为什么要分两层**：所有协议逻辑都在 Rust 里，可以在主机上跑单元测试（`cargo test -p bshell-android`，16 项）；
Kotlin 那层只搬字节，不解释协议，出错的面积很小。

## 2. 为什么 JNI 是手写的

本机 `crates.io` 不可用，所以拿不到 `jni` crate。桥接层因此手写，
但**函数表的下标不是猜的**——是用 C 探针从真正的 `jni.h` 里取出来的：

```powershell
# 用宿主 gcc + JDK 的 jni.h 编译（NDK 的 jni.h 会拉入 bionic 头，gcc 解析不了；
# 结构体布局由 JNI 规范固定，两者完全一致）
.\.tools\w64devkit\bin\gcc.exe -O0 -std=c11 `
    -o .tools\jni-oracle\jni-oracle.exe .tools\jni-oracle\jni-oracle.c `
    -I"F:\jdk-21.0.11\include" -I"F:\jdk-21.0.11\include\win32"
.\.tools\jni-oracle\jni-oracle.exe
```

输出（也就是 `crates/bshell-android/src/lib.rs` 里 `jni_abi` 模块中那些常量的来源）：

```
FindClass                        6
ThrowNew                         14
ExceptionOccurred                15
ExceptionClear                   17
DeleteLocalRef                   23
NewStringUTF                     167
GetStringUTFChars                169
ReleaseStringUTFChars            170
GetArrayLength                   171
NewByteArray                     176
GetByteArrayElements             184
ReleaseByteArrayElements         192
SetByteArrayRegion               208
sizeof(void*) = 8
```

`cargo test -p bshell-android` 里有一项测试就是核对这些数字；
下标错了会直接崩在手机上，所以这一步不能省。

桥接层刻意只暴露整数和 `byte[]`：不需要回调进 Kotlin，也不需要复杂的字符串编组。

## 3. 本机工具链

已经装好并验证过的部分：

| 组件 | 位置 | 状态 |
| --- | --- | --- |
| JDK 21 | `F:\jdk-21.0.11` | ✅ 已有 |
| Android SDK cmdline-tools | `.tools/android-sdk/cmdline-tools/latest` | ✅ |
| platforms;android-34 | `.tools/android-sdk/platforms/android-34` | ✅ |
| build-tools;34.0.0 | `.tools/android-sdk/build-tools/34.0.0` | ✅ |
| platform-tools (adb) | `.tools/android-sdk/platform-tools` | ✅ |
| NDK r26b (26.1.10909125) | `.tools/android-sdk/ndk/26.1.10909125` | ✅ |
| Rust `aarch64-linux-android` std | rustup 工具链内 | ✅ |
| Gradle 8.10.2 | `.tools/gradle-8.10.2` | ✅ |

### 环境里踩过的坑

1. **`sdkmanager` 连不上 dl.google.com**：它的 Java HTTP 栈在这个环境里会
   `IO exception while downloading manifest`，但同一个 JVM 用 `HttpClient` 访问
   Maven / Google Maven / Gradle 全都 200。所以 SDK 包是用 Node 直接从
   `repository2-3.xml` 里解析 URL 下载的（`.tools/sdk-fetch.mjs`）：
   ```powershell
   node .tools\sdk-fetch.mjs "platform-tools" "platforms;android-34" "build-tools;34.0.0" "ndk;26.1.10909125"
   ```
   在正常网络环境下直接 `sdkmanager "platforms;android-34" ...` 即可。

2. **`rustup target add aarch64-linux-android` 失败**：rustup 自己的下载器报错。
   改为用 Node 拉 `rust-std-1.98.1-aarch64-linux-android.tar.gz`，解压后把
   `lib/rustlib/aarch64-linux-android` 拷进 rustup 工具链的 `lib/rustlib/`。
   （这一步在工作区之外，需要放宽沙箱权限。）

3. **NDK 的 `aarch64-linux-android21-clang.cmd` 不能当链接器**：
   rustc 是直接 exec 链接器的，Windows 无法这样执行批处理文件，会报
   `exit code 255`。所以 `.cargo/config.toml` 里用的是真正的 `clang.exe`，
   并显式加上包装脚本本来会加的参数：
   ```toml
   [target.aarch64-linux-android]
   linker = "...\\bin\\clang.exe"
   rustflags = ["-C", "link-arg=--target=aarch64-linux-android21",
                "-C", "link-arg=--sysroot=...\\sysroot"]
   ```

4. **AGP 会把调试签名用的 keystore 写到 `%USERPROFILE%\.android`**，
   这在工作区之外、写入被拒，构建停在 `:app:validateSigningDebug`
   （`AccessDeniedException: C:\Users\<user>\.android\debug.keystore.lock`）。
   解决办法是在工作区内自己生成一个 keystore 并在 `build.gradle.kts` 里显式指定：
   ```powershell
   F:\jdk-21.0.11\bin\keytool.exe -genkeypair -v `
       -keystore android\app\debug.keystore `
       -storepass android -keypass android `
       -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 `
       -dname "CN=Android Debug,O=Bluetooth Shell,C=CN"
   ```
   注意 `signingConfigs { }` 必须写在 `buildTypes { }` **之前**，
   Kotlin DSL 是按顺序求值的。

5. **Gradle 下载慢**：`services.gradle.org` 这里只有 1.6 MiB/s，
   `https://mirrors.cloud.tencent.com/gradle/` 有 5.7 MiB/s，
   而且 SHA256 与官方公布的校验值完全一致。

6. 构建时会出现 `Couldn't open current thread, error = 5`（文件监视器）和
   `C:\Users\<user>\.android is writable` 的告警，**都是无害的**，
   构建会继续。想彻底消掉可以加 `org.gradle.vfs.watch=false`。

## 4. 构建

一条命令搞定（脚本会先编 Rust，再跑 Gradle）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\build-android.ps1
```

等价的手工步骤：

```powershell
# 1) 只编 Rust 核心（最快，用来验证协议层）
cargo build -p bshell-android --target aarch64-linux-android --release
#    -> target/aarch64-linux-android/release/libbshell_android.so

# 2) 编 APK
$env:JAVA_HOME = "F:\jdk-21.0.11"
$env:ANDROID_HOME = "$PWD\.tools\android-sdk"
$env:GRADLE_USER_HOME = "$PWD\.tools\gradle-home"      # 否则会去写 %USERPROFILE%\.gradle
$env:ANDROID_USER_HOME = "$PWD\.tools\android-user-home"
cd android
..\.tools\gradle-8.10.2\bin\gradle.bat --no-daemon assembleDebug
#    -> android/app/build/outputs/apk/debug/app-debug.apk
#       脚本会把它按版本号复制到 APK\bsh-android-<版本>.apk
```

`versionName` 不在这里写死：Gradle 直接解析 `Cargo.toml` 的
`[workspace.package] version`，和 Windows 端共用同一个版本号，
`versionCode` 由 `x*10000 + y*100 + z` 推出来。详见
[docs/VERSIONING.md](VERSIONING.md)。

`app/build.gradle.kts` 里的 `buildRustCore` / `copyRustCore` 两个任务负责把
`.so` 放进 `app/src/main/jniLibs/arm64-v8a/`，`preBuild` 依赖它们，所以
`assembleDebug` 一条命令就够。

只想支持更多 ABI 时，先补上对应的 Rust 标准库：

```powershell
rustup target add armv7-linux-androideabi x86_64-linux-android
```
再把 `app/build.gradle.kts` 里的 `abiFilters` 和 `rustTarget` 扩成多目标。

## 5. 验证过的内容

**构建产物**（`APK\bsh-android-1.0.0.apk`，约 1.2 MB）：

```
package: name='com.bshell.sender' versionCode='10000' versionName='1.0.0'
sdkVersion:'26'  targetSdkVersion:'34'  compileSdkVersion='34'
uses-permission: BLUETOOTH (maxSdk 30)
uses-permission: BLUETOOTH_ADMIN (maxSdk 30)
uses-permission: BLUETOOTH_CONNECT
uses-permission: BLUETOOTH_SCAN  usesPermissionFlags='neverForLocation'
launchable-activity: com.bshell.sender.MainActivity
native-code: 'arm64-v8a'
```

* `lib/arm64-v8a/libbshell_android.so` 在包里，是合法的 ELF64 AArch64 共享库，
  导出全部 14 个 `Java_com_bshell_sender_BshNative_*` 符号。
* `apksigner verify` 通过（用工作区内的调试 keystore 签名）。

**JNI 桥接在真实 JVM 上跑过**——这是没有手机也能验证手写函数表的唯一办法：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\test-jni-host.ps1
```

它把同一个 cdylib 编成宿主 DLL，用桌面 JVM 加载
`tools/jni-host-test/com/bshell/sender/BshNative.java`（与 Kotlin 同名同签名），
然后调用**每一个** native 方法，27 项断言全过：

```
  ok  nativeProtocolVersion() == 1
  ok  nativeTakeOut returned the HELLO frame (42 bytes)
  ok  nativeFeed decoded one frame
  ok  nativeMode reported the granted shell mode
  ok  the event is HELLO_OK
  ok  an EXEC frame was queued
  ok  stdout and exit became two events
  ok  an oversized frame marks the stream fatal
  ok  nativeFatalMessage explains why: frame of 4194304 bytes exceeds the 1048576 byte limit
  ok  an invalid handle raises IllegalStateException from Rust
JNI host test passed: 27 checks
```

这一遍覆盖了桥接层用到的**每一个**函数表下标：`FindClass(6)`、`ThrowNew(14)`、
`ExceptionOccurred(15)`、`ExceptionClear(17)`、`DeleteLocalRef(23)`、
`NewStringUTF(167)`、`GetStringUTFChars(169)`、`ReleaseStringUTFChars(170)`、
`GetArrayLength(171)`、`NewByteArray(176)`、`GetByteArrayElements(184)`、
`ReleaseByteArrayElements(192)`、`SetByteArrayRegion(208)`。
下标写错不会温和报错，而是调到别的 JNI 函数上直接崩，所以这一步是必须的。

## 6. 安装与使用

```powershell
# 手机开 USB 调试后（用发布出来的版本化 APK）
.\.tools\android-sdk\platform-tools\adb.exe install -r APK\bsh-android-1.0.0.apk
```

1. 先在 Android 设置里把手机和电脑**配对**。
2. 电脑上跑 `bsh-server`（默认蓝牙模式），记下横幅里的 **token**。
3. 手机打开 App → 下拉列表选那台电脑 → 填 token → Connect。
4. 在命令框输入命令 → Send；输出实时滚动，结束后显示 `[exit N]`。

蓝牙自检可以在电脑上先跑一遍，确认服务真的被广播了：

```powershell
.\target\x86_64-pc-windows-gnu\release\bsh-server.exe --bt-self-test
```

## 7. 界面语言

界面**默认就是简体中文**，不需要把手机语言设成中文：

| 文件 | 作用 |
| --- | --- |
| `res/values/strings.xml` | 默认资源 = 简体中文，任何系统语言下都生效 |
| `res/values-en/strings.xml` | 英文，系统语言是英文时才用 |

两份资源的 key 集合必须一一对应（改动后可以这样核对：

```powershell
$utf8 = [System.Text.Encoding]::UTF8
$zh = [IO.File]::ReadAllText("android\app\src\main\res\values\strings.xml", $utf8)
$en = [IO.File]::ReadAllText("android\app\src\main\res\values-en\strings.xml", $utf8)
$k = { param($t) [regex]::Matches($t,'name="([^"]+)"') | % { $_.Groups[1].Value } | Sort-Object }
Compare-Object (& $k $zh) (& $k $en)
```

注意别用 `Get-Content` 直接读——Windows PowerShell 5.1 默认按 ANSI 码页解码，
UTF-8 的中文会显示成乱码，容易误判成文件坏了。

汉化不是只翻译 XML：**Kotlin 侧原来有几处硬编码英文会显示在界面上**，也都处理了。

* 输出区的标记（`> 命令`、`[退出码 N]`、`=== 已连接 ===`、`[标准错误]` …）
  全部改成字符串资源。
* **断开原因**原来是拼接好的英文句子。现在 `BluetoothShellLink` 只回传
  `reason_*` 字符串资源 id，由 Activity 去取本地化文本——这样这个类里
  不会漏出硬编码英文，也不会把 `Context` 泄进长生命周期的线程。
* **握手信息**原来是 Rust 引擎拼的英文散文
  （`bsh-server 0.1.0 on windows/x86_64`、`mode exec` …）。
  现在引擎改发 `key=value` 行：
  ```
  version=1
  server=bsh-server 0.1.0
  os=windows/x86_64
  mode=shell
  shell=cmd.exe
  cwd=C:\
  ```
  界面按 key 翻译成中文标签（「协议版本」「服务端」「会话模式」…），
  所以屏幕上不会出现英文散文。格式认不出来时原样显示，至少不丢信息。
  这个约定两边都有测试锁着：Rust 侧 `hello_ok_teaches_the_engine_which_mode_it_got`，
  Java 侧 `HostTest` 断言每一行都含 `=`。
* 应用名默认是「蓝牙 Shell」，英文环境显示「Bluetooth Shell」。

仍然保留英文的部分（都属于技术细节，不是界面文案）：
logcat 日志、发给服务端的 `BYE` 原因字符串、以及来自 Rust 协议层的诊断信息
（例如「frame of 4194304 bytes exceeds ...」，会显示在中文的 `[协议错误]` 前缀之后）。

## 8. MIUIX 版 Codex 快捷入口

`android-miuix` 的终端功能键区有一颗 Codex 键。它只发送连接设备 PATH 中的
`codex` 命令，不覆盖远端模型、沙箱或审批配置，也不加入会话恢复选择器。启动面板
可以填写远端项目目录，留空时沿用当前 shell 目录。目录会按设备保存，换设备不会串用。

常驻 shell 连接直接把命令写入当前 PTY。exec 连接会保留链路地址、token 和执行身份，
关闭旧链路后临时重连常驻 shell，再发送命令。这个显式重连跳过旧会话自动附着，避免
Codex 命令进入错误会话。执行端仍授予 exec、重连失败或目录无法安全引用时，待启动
状态会清理并显示错误。Codex 未安装或未登录产生的远端错误仍由终端原样显示。

高权限开关默认关闭。打开后必须经过二次确认，才会追加
`--dangerously-bypass-approvals-and-sandbox`。

## 9. 真机验证记录

在一台 **Android 16 (API 36) / arm64-v8a** 的平板上，通过 **真实蓝牙 RFCOMM** 连到本机
Windows（`02:00:00:00:00:01`，RFCOMM 通道 4）跑通了完整链路：

| 验证项 | 结果 |
| --- | --- |
| 安装 / 启动 | ✅ 无 `dlopen` 失败、无 `UnsatisfiedLinkError` |
| 原生库加载 + JNI | ✅ 界面显示「协议 v1 · Rust 核心已加载」 |
| 中文界面 | ✅ 全部文案、按钮、提示均为中文 |
| 设备列表 | ✅ 正确列出已配对的电脑 |
| 蓝牙连接 + 握手 | ✅ 服务端日志 `connection from 02:00:00:00:00:02 over bluetooth` |
| token 认证（错） | ✅ 服务端 `presented an invalid token`，界面显示「[错误码 2] invalid token」 |
| token 认证（对） | ✅ 中文握手信息：协议版本 / 服务端 / 运行平台 / 会话模式 / 解释器 / 工作目录 |
| exec 模式执行命令 | ✅ `ver` 输出正确，显示「[退出码 0] 这是第 1 条命令」 |
| **常驻 shell 状态保留** | ✅ `set MARK=...` 后 `echo %MARK%` 输出 `shellmode-ok`；`cd /d %TEMP%` 后 `cd` 保持同一路径 |
| exec 模式对照 | ✅ 同样两条命令在 exec 模式下 `echo %MARK%` 输出字面量 `%MARK%`，证明上面的保留确实来自 shell 模式 |
| 超时 | ✅ `timeout=1500` + `ping -n 30` → 服务端 `killed process tree`，界面「[退出码 1，超时被杀]」 |
| 取消 | ✅ 运行中点「取消」→ 服务端 `cancel ... flags=killed`，界面「[已取消]」 |

### 这次真机测试暴露并修掉的两个问题

1. **常驻 shell 完全不生效**（用户报的）。根因是服务端默认 `--mode exec`，
   客户端的模式请求被静默忽略。已改成 `--mode auto` 默认 + 强制时 WARN 日志 +
   客户端在模式不一致时明确提示。

2. **shell 模式下超时字段静默无效**。常驻解释器没有「单条命令结束」的时刻，
   所以超时无从施加。现在勾选常驻 shell 时该输入框会禁用，并显示
   「常驻 shell 模式下不适用（一个会话只有一个进程）」。

### 连接状态下切换模式

会话模式是**握手时定下的**，中途改不了。所以拨动「常驻 shell」开关时，
App 会自动**用新模式重连一次**——从用户角度看就是拨一下开关就切过去了。

连拨两次也没问题：第二次会覆盖掉第一次的目标模式，最后按当前勾选状态重连，
不会出现「界面显示 shell 而实际会话是 exec」这种对不上的情况。
没连上的时候拨开关只是记下选择，下次连接时生效。

真机实测（服务端日志）：

```
# 先以 exec 连接，然后勾选「常驻 shell」
11:15:52 connection from 02:00:00:00:00:02 over bluetooth
11:16:07 connection from 02:00:00:00:00:02 over bluetooth
11:16:07 shell session peer=02:00:00:00:00:02 pid=30940 shell=cmd.exe   ← 切过去了

# 再取消勾选，切回 exec
11:13:22 shell session ... ended, code=0
11:13:22 connection from 02:00:00:00:00:02 over bluetooth               ← 新连接，无 shell session
```

界面上会显示：

```
=== 切换会话模式为 shell，正在用新模式重连 ===
=== 已断开：已主动断开 ===
=== 已连接 ===
会话模式：shell（常驻解释器，保留状态但没有退出码）
```

> 「已主动断开」而不是「连接失败」：主动 `close()` 时读取线程也会抛 IOException，
> 之前会被误报成红色的连接失败，看着像出错了。

### 超时的三种取值

超时输入框旁边的「不限超时」勾选框对应协议里的 `TIMEOUT_NONE`：

| 界面状态 | 发出的值 | 含义 |
| --- | --- | --- |
| 勾上「不限超时」 | `-1` | 这条命令永不超时，无视服务端默认值 |
| 输入框留空 | `0` | 不表态，用服务端默认值 |
| 输入框填数字 | 该数字 | 超过这么多毫秒就杀掉进程树 |

JNI 层把负数映射成 `TIMEOUT_NONE`（见 `jni.rs`），
`tools/jni-host-test` 里有一项断言专门验证这个映射。

服务端如果配了 `--max-timeout-ms`，那是硬上限，连「不限超时」也会被压到上限。

**真机实测**（服务端 `--timeout-ms 2000`，同一条 `ping` 命令）：

```
# 超时框留空 -> 服务端默认值生效
exec peer=... id=1 timeout=2000ms cmd="ping -n 5 127.0.0.1"
WARN  pid 36164 exceeded its 2000 ms timeout, killing process tree
exit id=1 code=1 flags=timed-out in 2015 ms

# 勾上「不限超时」-> 跑完
exec peer=... id=2 timeout=none cmd="ping -n 4 127.0.0.1"
exit id=2 code=0 flags=ok in 3153 ms
```

界面上同步显示「[退出码 1，超时被杀]」和「[退出码 0]」；勾上「不限超时」后输入框变灰
并提示「已选择不限超时」。

### 连接重试

安卓的 `BluetoothSocket.connect()` 很容易第一次就失败——尤其在对端刚重启、蓝牙栈里
还残留半开 ACL 链路的时候。报错是那句很误导人的

```
read failed, socket might closed or timeout, read ret: -1
```

看着像读失败，其实是**连接失败**。所以 `BluetoothShellLink` 现在会重试 3 次
（退避 1.2s、2.4s），而且**每次重试都重新做一遍服务发现**，对端换了 RFCOMM 通道也能自愈。

试的过程中状态栏显示「连接失败，正在重试（第 n/3 次）…」；
**三次都失败后**，最终提示会写清是重试用尽，而不是只丢一句连接失败：

```
已断开：连接失败（已尝试 3 次）（read failed, socket might closed or timeout, read ret: -1）
```

真机实测（服务端故意不启动）的 logcat：

```
W BshLink : connect attempt 1/3 failed: read failed, socket might closed or timeout, read ret: -1
W BshLink : connect attempt 2/3 failed: read failed, socket might closed or timeout, read ret: -1
W BshLink : connect attempt 3/3 failed: read failed, socket might closed or timeout, read ret: -1
W BshLink : giving up after 3 attempts
```

服务端在的时候是第一次就连上，不会出现「已尝试 N 次」这句话。

### 自动化测试时的一个坑

用 `adb shell input text` 输入 token 时，**中文输入法会把拉丁字母当拼音吞掉**
（实测字段里变成「他不来他变了tablettab」）。自动化测试前要先把输入法切到
`com.android.inputmethod.latin/.LatinIME`，测完记得换回去。

另外 **`input text` 里的 `%s` 空格转义在这台设备上不生效**，需要空格就用
`input keyevent 62` 单独注入。

## 10. 已知限制

* ~~手机 ↔ 电脑的真实蓝牙收发没有实测~~ —— **已在真机上跑通，见第 9 节**。
* 只编了 `arm64-v8a`（现代手机都够用）。
* 界面走的是最朴素的 `android.app.Activity` + XML，没有引入 androidx，
  目的是让 Gradle 少下载依赖、降低在受限网络下构建失败的概率。
* `BluetoothAdapter.getDefaultAdapter()` 在新的 API 上是 deprecated 的，
  编译期有告警；功能不受影响。
