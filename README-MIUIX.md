# bsh_miuix —— bsh 的 MIUIX（Compose）界面分叉版

> 一句话：**把 bsh 安卓发送端的界面换成 MIUIX（Compose）的实现**，其余（协议、Rust 核心、
> 执行端）原样保留。版本号与原项目一致，只在安卓显示版本和产物名后加 **`-m`**。


**许可：GPL-3.0-only（自由软件，开源）**（全文见 [LICENSE](LICENSE)）。

> ⚠️ 本行**改过两次**：分叉早期写过宽松开源协议 ✗ → 2026-10-02 改成闭源专有 ✗ →
> **2026-10-05 起改为 GPL-3.0-only 开源** ✓（见 [NOTICE.md](NOTICE.md) 第二节）。
> 现在可以直接复用 GPLv3 / Apache-2.0 的代码，只要求保留版权头、声明修改、附许可副本 ✓
> 随包的第三方组件（含 1 个 MIT）仍按其各自许可分发 ✓ 这一条必须如实保留 ✓

## 0. 当前状态（2026-10-04 更新 —— 下面 §3 及之后是历史记录，可能过时）

| 项 | 值 |
|---|---|
| **当前产物** | `APK\bsh-android-1.43.97-m.apk`（`versionName 1.43.97-m`） |
| **终端实现** | **直接用 Termux 的 `terminal-emulator` + `terminal-view`**（上游 commit `8629e63` ✓ Apache-2.0 ✓ 见 [NOTICE.md](NOTICE.md) 第三节）—— 自研那份的缩放重排反复出问题（§30–§35），第 132 轮整体换掉 ✓ |
| **许可** | **GPL-3.0-only 开源**（自 1.43.97-m 起 ✓ 此前是专有 ✗）|
| **界面重写** | **五个阶段全部完成并真机验证** ✓（① 四栏外壳+终端含缩放 ② 连接设置 ③ 文件传输+目录浏览 ④ 设置+许可 ⑤ 平板双栏与清理）|
| **传输** | WiFi 上传/下载 ✓ 蓝牙上传/下载 ✓ 均**逐字节（md5）验证**过 ✓ 目录浏览/就地复制移动（蓝牙与 WiFi 两条路）✓ |
| **源码版本** | 见 [Cargo.toml](Cargo.toml) 中的 workspace.package.version，安卓客户端显示时附加 -m。 |

> 以下为开发记录。构建入口和当前各组件路径见 [仓库首页](README.md)。

> **已定：本分叉自 2026-10-05 起以 GPL-3.0-only 开源**（此前一段时间的口径是闭源专有 ✗）。
> 转开源之后的直接影响：**GPLv3 / Apache-2.0 的现成代码可以直接用** ✓
> 只要求三件事：**保留原始版权头**、**声明修改**、**随包附许可副本** ✓
> （随 APK 分发的第三方组件声明见
> `android-miuix/app/src/main/assets/oss-licenses.txt`（由 `.tools/gen-oss-licenses.ps1` 生成）✓
> **正式声明见 [NOTICE.md](NOTICE.md)**：项目来源、许可、第三方来源与修改、商标与关联、隐私、
> 使用与安全 ✓ `LICENSE` 与 `NOTICE.md` 在构建时被复制进 APK 的 `assets/legal`
> （单一来源仍在仓库根）✓ Apache-2.0 副本在 `licenses/Apache-2.0.txt` ✓）
>
> **终端仿真直接用 Termux 的代码** ✓（`terminal-emulator` + `terminal-view`，
> 上游 commit `8629e63`，Apache-2.0 ✓ 来源/范围/修改逐条写在
> [NOTICE.md](NOTICE.md) 第三节 ✓）
> 旧铁律"任何 GPL 项目（KernelSU / Termux …）的代码一律不复制"**作废** ✗ ——
> 新口径：**可以用，但必须保留版权头 + 声明修改 + 附许可副本** ✓
> （KernelSU 的代码仍然没有引入：我们用 root 是发命令，不是抄它的代码 ✓）

## 1. 三条硬约束（都已落实并有证据）

| 约束 | 怎么保证的 |
|---|---|
| **绝不改动原工程** `F:\AI\Bluetooth shell` | 克隆前后对原工程 117 个源码文件做 SHA256 指纹比对，克隆后、装完工具链后、构建完 APK 后**各复核一次**，全部一致。指纹留在 `.tools\manifest-before.txt` / `manifest-after.txt` |
| **源码是克隆进来的，不是共享原工程** | 本目录自带 `crates/ android/ docs/ scripts/ magisk/ Cargo.toml …`。注意 `android-miuix` 复用的是**本目录的** `android/app/src/main/java`，不是原工程那份 |
| **工具链与原工程分开** | Gradle / JDK / Android SDK / NDK 在 `C:\tools`，Gradle 依赖缓存在 `E:\gradle-home`。原工程的 `.tools` 全程只读 |

## 2. 版本号规则（-m 只出现在两处）

| 位置 | 值 | 为什么 |
|---|---|---|
| `Cargo.toml` 的 `version` | `1.43.25`（**纯数字**） | `versionCode` 要按 x.y.z 推成整数（`14325`）；`scripts/version.ps1` 也按 `^\d+\.\d+\.\d+$` 校验。写成 `1.50.0-m` 会让这两处一起崩 |
| 安卓 `versionName` | `1.43.25-m` | 显示给用户看的那一层 |
| APK 文件名 | `bsh-android-1.43.25-m.apk` | 产物名那一层 |
| `applicationId` | `com.bshell.sender.miuix` | **与原版不同**，所以 `-m` 版能和原版**同时装在手机上对比**，互不覆盖 |
| 应用名 | `BSH Miuix` | 桌面图标文字必须能分辨 |

**版本线怎么走（2026-10-02 用户决定，最终版）**：

| 阶段 | 版本号 |
|---|---|
| **调试期**（界面还没重写完、还不能正式用） | **继续走老的 `1.43.z-m`** 线 |
| **正式能用的那一版** | 升到 **`1.50.0-m`** |
| 之后的修 bug | 在 1.50 线上递 `z`：`1.50.1-m`、`1.50.2-m` … |

理由：界面重写确实是大更新，但**还在调试的包不该占用大版本号** —— 大版本号要留给"真的能给别人用"的那一版。
调试期用老号，用户一眼就能看出"这还是没做完的中间包"。

- ⚠️ 期间曾经误升到 `1.50.0-m` 并装过机（`versionCode 15000`），**已作废**；退回 `1.43.25-m` 装机会触发
  Android 的**降级保护**，要 `adb install -r -d`（或先卸载）。
- **原工程那条线完全不受影响**：`F:\AI\Bluetooth shell\Cargo.toml` 仍是 `1.43.17`，一个字没动（117 个文件 SHA256 为证）。
- 原项目「给用户测过的版本号不要复用」的硬规矩照样适用：任何一个包给人看过之后，下次构建就要换号。

## 3. 当前进度

### ✅ 阶段 0：可编译验证（已完成）
`android-miuix/app` 里是一个**空壳**（`MiuixMainActivity.kt`），它证明了三件事：

1. **新工具链能出 APK**：Gradle 9.8.0 + AGP 9.4.1 + Kotlin 2.4.20(compose 插件) + compileSdk 36
2. **MIUIX 组件能调用**：`MiuixTheme` / `Scaffold` / `TopAppBar` / `Text`
3. **1843 行的原版 `TerminalView` 能原样嵌进来**（`AndroidView`）—— 这是整个迁移方案的关键前提，
   终端模拟器（ANSI 解析、选区、宽字符、备用屏幕）**一行都不用重写**

实测产物（2026-10-02，当前发布版）：

```
bsh-android-1.50.0-m.apk   10,878,609 字节
  versionCode 14319   versionName 1.43.19-m
  minSdk 26   targetSdk 36   compileSdk 36
  native-code: arm64-v8a（libbshell_android.so 435,152 字节）
  launchable-activity: com.bshell.sender.miuix.MiuixMainActivity
  label: BSH Miuix
  assets/: LICENSE(1,888) + NOTICE.md(6,809) + oss-licenses.txt(17,040)   ← 声明随包分发
```

> 旧版本按确切文件名归档在 `APK\old\`：`1.43.17-m`（首版，无声明文件）、`1.43.18-m`（声明里写错了版本号，
> 立刻被 `1.43.19-m` 取代）。

> ⚠️ 体积与预期：可行性评估时按 release 估的是 4–6 MB，实际这个是 **debug 且未开混淆** 的
> 10.4 MB（Compose 运行时的 debug 变体很大）。开 R8 的 release 版能压回去，但那要先补
> MIUIX/Compose 的 keep 规则，没有验证过，别当成已知结论。

### ✅ 阶段 1：四栏外壳 + 终端页（已完成，真机验证过）

`bsh-android-1.43.20-m.apk`（10.45 MB）已在华为发送端装好跑通，截图在 `.tools/shots/`：

| 做完了什么 | 在哪 |
|---|---|
| **四栏外壳**：`NavigationBar` + `HorizontalPager`，滑动与点按改**同一个** page 状态 | `ui/MainShell.kt` |
| **终端页**：`AndroidView(TerminalView)`（原版 2017 行，一行没重写）+ 三排功能键 + 输入行 | `ui/TerminalPage.kt` |
| **会话控制器**：连接 / 握手 / 输出 / 输入 / 远端 shell 退出后自动重连 + 熔断 | `session/TerminalSession.kt` |
| **终端缩放**（本轮新要求）：双指捏合 + `A-`/`A+` 键，默认 30px、范围 20–64px、存盘 | `TerminalView.setTextSize()` + §10 |
| 终端图标 `>_`：自己画的矢量（MIUIX 图标集里没有终端语义的；Termux 的不能搬） | `ui/TerminalTabIcon.kt` |

**实测证据**：`A+` 连点 5 次后 SharedPreferences 里是 `terminal_text_size_px = 40.0`（30+5×2 ✓），
进程无崩溃；四栏与终端页截图见 `.tools/shots/shell-1.43.20.png` / `terminal-1.43.20.png`。

**关键实现点（下一轮别踩）**：
- 图标访问器是 **`MiuixIcons.Link`**（不是 `.Extended.Link`），还有 `MiuixIcons.Light/Regular/Heavy` 三个字重变体
  —— 用 `javap` 从 AAR 里确认的，猜会编译不过
- `ShellLink.Disconnect` 是**嵌套类**，写 `Disconnect` 报 "overrides nothing"
- `MiuixTheme` 有 `colorScheme` / `textStyles`，但**没有** `dimens` / `shapes`
- `startBlink()` 只能调一次 → 放 `AndroidView(factory=)`，别放 `update`/重组里

### ⏳ 阶段 2–5（方案已定，未开始）

用户 2026-10-02 定调：阶段 0 那个是**验证壳**（大标题 + 一行字 + 黑框），**不好看，界面要重写**；
方向是**参考 KernelSU 的观感**，底部四栏固定为：

> **① 连接设置　② 终端　③ 文件传输　④ 设置**


分阶段：① 四栏外壳 + 终端页 ✅ → ② 连接设置 → ③ 文件传输 + 浏览器 → ④ 设置 + 主题 → ⑤ 平板与清理。

## 4. 怎么构建

```powershell
# 默认：clean 构建 + 发布到 bsh_miuix\APK\
.\scripts\build-android-miuix.ps1

# 常用变体
.\scripts\build-android-miuix.ps1 -Incremental    # 不 clean，更快（但可能残留两份 .so）
.\scripts\build-android-miuix.ps1 -SkipRust       # 只重跑 Gradle
.\scripts\build-android-miuix.ps1 -NoPublish      # 只编译
.\scripts\build-android-miuix.ps1 -Bump minor     # 先把中版本 +1（改的是本目录的 Cargo.toml）

# 安装到真机（设备已开 USB 调试）
C:\tools\android-sdk\platform-tools\adb.exe install -r "APK\bsh-android-1.50.0-m.apk"
```

脚本自己会设好 `JAVA_HOME` / `ANDROID_HOME` / `GRADLE_USER_HOME`，不依赖当前 shell 的环境。

> 本机执行策略禁止直接跑 `.ps1`，要么用
> `powershell -ExecutionPolicy Bypass -File .\scripts\build-android-miuix.ps1`，
> 要么先 `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`（原工程的脚本有同样限制）。

只编客户端：`-m` 版改的是发送端；执行端（`android\server`）保持原样，仍由原工程的
`scripts\build-android.ps1` 构建。测试期两侧版本号允许不一致（原项目规则）。

## 5. 工程结构（本目录）

```
bsh_miuix\
├─ android-miuix\            ← -m 版（Kotlin 2.4 + Compose + MIUIX）
│  ├─ settings.gradle.kts       rootProject = BluetoothShellMiuix
│  ├─ build.gradle.kts          版本矩阵（AGP 9.4.1 / compose 插件 2.4.20）
│  └─ app\
│     ├─ build.gradle.kts       版本号读取、-m 后缀、复用源码、Rust 核心任务
│     ├─ shared-src\            【生成物】原客户端非界面源码的同步副本，勿手改
│     └─ src\main\
│        ├─ AndroidManifest.xml 权限与原版逐条一致，入口换成 MiuixMainActivity
│        ├─ java\...\miuix\MiuixMainActivity.kt   阶段 0 空壳（后续按页替换）
│        └─ res\values\strings.xml                只放新增字符串（app_name_miuix）
├─ android\                  ← 原客户端/执行端（Kotlin 1.9 + XML），**保持原样作参照**
├─ crates\ docs\ scripts\ magisk\ …  克隆来的原项目内容
└─ .tools\                   探针、日志、工具链备忘（TOOLCHAIN.md）、官方 SDK zip 备份
```

**复用的原客户端源码**（通过 `syncSharedClientSources` 任务同步进 `app\shared-src`）：
`TerminalView.kt` / `ShellLink.kt` / `ShellTransport.kt` / `EventCodec.kt` / `BshNative.kt`
—— 这五个文件零外部依赖（连 androidx 都不 import），只用 `R.string.*`，所以原版 `res` 也一起共享。

**被排除的**：原版 `MainActivity.kt`（3810 行、122 个函数，View/XML + ViewBinding 那套界面）
由 Compose 版顶掉。

## 6. 实测踩到的坑（照老配方写会直接失败）

1. **AGP 9 起 Kotlin 内置**：不能再挂 `org.jetbrains.kotlin.android`（报 "no longer required since
   AGP 9.0"）；`android.kotlinOptions {}` 改成顶层 `kotlin { compilerOptions { jvmTarget } }`。
2. **AGP 9 没有按文件排除源码的能力**：`AndroidSourceDirectorySet` 只剩 `srcDir`/`directories`
   （`exclude` 不存在），变体 API 的 `SourceDirectories.Flat` 也只有 `addStaticSourceDirectory`
   —— 都是 javap 查 `gradle-api-9.4.1.jar` 确认的。所以用 Gradle 的 `Sync`（`CopySpec.exclude`
   是 Gradle API，没被弃用）同步一份到 `shared-src\`。
3. **Gradle 9.8 的 Kotlin DSL 把 AGP 弃用当错误**：`srcDir` / `srcDirs` / `tasks.registering`
   都是**编译错误**（不是警告），必须用 `directories` / `tasks.register<T>(name)`。
4. **`sdkmanager` 在 FClash TUN 模式下是坏的**（`Failed to download any source lists!`），
   绕法是解析官方 `repository2-3.xml` 按 sha1 下 zip 手工落位；build-tools 包内根目录名是
   `android-16`/`android-37.0`，**必须改名为版本号目录**。
5. Gradle 原生文件监视在沙箱下报 `Couldn't open current thread, error = 5` →
   `org.gradle.vfs.watch=false`。

## 7. 与原项目的关系（一句话）

原项目一个字都没动（有 117 个文件的哈希为证）；`-m` 版是**独立可构建**的分叉，
共用同一套线协议与 Rust 核心，只把发送端的界面换成 MIUIX。

---

## 最新进度速查（2026-10-04，追加）


| 阶段 | 状态 |
|---|---|
| ① 四栏外壳 + 终端页（**含缩放**）| ✅ 真机验证 |
| ② 连接设置（设备/扫描/配对/身份/token）| ✅ 真机验证 |
| ③ 目录浏览器（列目录/复制/移动/属性）| ✅ **端到端** |
| ③ **WiFi 下载** | ✅ **逐字节**（5,986,702 ✓）|
| ③ **WiFi 上传** | ✅ **逐字节**（5,803,220 ✓）|
| ③ 蓝牙上传（4ms 泵）/ 蓝牙下载（事件流）| ✅ **两条都已端到端验证**（下载 257,159 字节 md5 一致 ✓ 上传 5,803,220 字节 md5 一致 ✓）|
| ④ 设置页（权限/默认值/字号/关于+许可）| ✅ 真机验证 |
| ⑤ 平板双栏 / 清理旧 XML / 删阶段 0 空壳 | ✅ 双栏已做并真机验证（≥600dp 竖栏）✓ 死代码与死字符串已清 ✓ |

**当前产物**：`APK\bsh-android-1.43.36-m.apk`（版本号 `1.43.36`）
**原工程**：117 个文件 SHA256 逐一比对，**变了 0 个** ✓

### 三条最容易再踩的

1. **`android-miuix/gradle.properties` 里 `org.gradle.caching=false` 是有意关的** ✗ 别改回 `true` ✓
   —— 开着的时候连续四次构建产出的 APK **字节数完全相同** ✓ 源码改了也白改 ✓ 而且 `BUILD SUCCESSFUL` ✗
2. **清单里 `android:launchMode="singleTop"` 不能删** ✗
   —— 删了之后 adb `am start` 发来的意图**不会进 `onNewIntent`** ✓ 报告却显示"已投递" ✗ 表现为"脚本发了命令但什么都没发生" ✗
3. **改代码用 `edit` 工具，别用 `String.Replace`** ✗
   —— 后者替换**所有**匹配 ✓ 锚点重复就会把别处也改坏 ✓（`val target = when {` 上栽过 ✓）