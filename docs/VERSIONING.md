# 版本号与产物发布

## 1. 规则

版本号是 `x.y.z`：

| 位 | 什么时候 +1 | 例子 |
| --- | --- | --- |
| **x** 大版本 | 新增了较多功能 | 加了整个安卓端、加了 shell 模式 |
| **y** 中版本 | 更新较少 | 加了「不限超时」选项 |
| **z** 修复版本 | 修 bug | 修好「常驻 shell 不生效」、修好连接重试提示 |

`x` 位进位时 `y`、`z` 归零，`y` 进位时 `z` 归零。

## 2. 单一来源

版本号只写在**一个地方**：

```
Cargo.toml  ->  [workspace.package] version = "1.0.0"
```

两边都从它读，所以同一版本的两端永远对得上：

* Windows 端：`crates/*/Cargo.toml` 里都是 `version.workspace = true`，
  `bsh-server --version` 打印的就是它。
* Android 端：`android/app/build.gradle.kts` 直接解析这个文件，
  `versionName` 用它，`versionCode` 由 `x*10000 + y*100 + z` 推出来
  （Android 要求 versionCode 是递增整数）。

只有 `scripts/version.ps1` 会改这一行，而且是**按行锚定**替换的——
用 `version\s*=` 这种子串正则会误伤同一段里的 `rust-version = "1.70"`（踩过这个坑）。

## 3. 产物位置

| 产物 | 目录 | 命名 |
| --- | --- | --- |
| Android APK | `APK\` | `bsh-android-<x.y.z>.apk` |
| Windows 服务端 | `win-server\` | `bsh-server-<x.y.z>.exe` |
| Windows 参考客户端 | `win-server\` | `bsh-client-<x.y.z>.exe` |

`bsh-client` 也放在 `win-server\` 里，因为它是 Windows 侧的排障工具
（TCP / 蓝牙都支持），方便和服务端配同一个版本号一起带走。

### 顶层只留最新版，旧版进 `old\`

```
APK\
  bsh-android-1.0.2.apk        <- 当前版本
  old\
    bsh-android-1.0.0.apk
    bsh-android-1.0.1.apk

win-server\
  bsh-server-1.0.2.exe         <- 当前版本
  bsh-client-1.0.2.exe
  old\
    bsh-server-1.0.0.exe
    bsh-server-1.0.1.exe
    bsh-client-1.0.0.exe
    bsh-client-1.0.1.exe
```

这件事是**发布时自动做的**：`build.ps1` / `build-android.ps1` 复制完新产物后，
会把顶层不属于当前版本的文件挪进 `old\`。判断依据是**确切文件名**而不是通配符,
否则版本号 `1.0.2` 会把 `1.0.20` 的产物也当成当前版本。

要手工整理（比如从别处拷了旧版本进来）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\tidy-releases.ps1
```

## 4. 发版

一条命令，两端同一个版本号：

```powershell
# 修复版本 +1（默认）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1

# 新增了较多功能
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump major

# 更新较少
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump minor

# 不改版本号，只按当前版本重新构建
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\release.ps1 -Bump none
```

`release.ps1` 做四件事：加一次版本号 → 跑全量测试 → 构建并发布 Windows 端 →
构建并发布安卓端 → 打印两端产物路径。

### 只构建一端

```powershell
.\scripts\build.ps1                    # Windows 端
.\scripts\build-android.ps1            # 安卓端
```

这两个脚本的 `-Bump` **默认是 `none`**，也就是不改版本号——它们是开发时的反复构建。
要改版本号就显式传，例如 `-Bump patch`。

> 为什么默认不改？版本号是**整个项目**的版本号。如果每编译一次就自动 +1，
> 先编服务端再编 APK 就会变成 1.0.1 和 1.0.2，两端的版本号反而对不上了。
> 所以「每次构建都往上走」这件事由 `release.ps1` 统一做一次。

## 5. 每个版本都有什么

| 版本 | 内容 |
| --- | --- |
| 1.0.2 | 修复：主动断开（例如切换会话模式）被误报成「连接失败」，现在显示「已主动断开」 |
| 1.0.1 | 修复：连接状态下无法切换 exec / 常驻 shell，现在拨开关即自动用新模式重连 |
| 1.0.0 | 首个完整版本：Windows 服务端（蓝牙 RFCOMM/SPP + SDP、exec/shell 两种模式、超时与取消、策略、编码转码、优雅退出）+ Android 发送端（中文界面、连接重试、不限超时、模式热切换）+ JNI 桥在真实 JVM 上验证 |

## 6. 两个编码上的坑

这台机器上是 **Windows PowerShell 5.1**，它读 `.ps1` 时按 ANSI 码页解码：

* **`.ps1` 必须存成「UTF-8 带 BOM」**，否则文件里的中文会让解析器报错
  （`Missing closing '}'`、`The string is missing the terminator`）。
* **`.cmd` 要存成 OEM 码页（简体中文是 GBK/936）**，因为 `cmd.exe` 按控制台码页读批处理。
  存成 UTF-8 的话 `echo` 出来的中文是乱码。

改完脚本记得确认一下：

```powershell
# .ps1 的前三个字节应该是 239,187,191（UTF-8 BOM）
([IO.File]::ReadAllBytes('scripts\release.ps1')[0..2]) -join ','
```
