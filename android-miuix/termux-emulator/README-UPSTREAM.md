# 上游来源与许可（termux-emulator）

本模块的 Java 源码**直接来自 Termux 项目**，不是本项目自研。

| 项 | 值 |
|---|---|
| 来源仓库 | <https://github.com/termux/termux-app> |
| 上游模块 | `terminal-emulator` |
| 上游版本 | commit `8629e632fcb95da272221be327db653fb24befe9`（2026-09-26） |
| 许可 | **Apache-2.0** |
| 许可依据 | 上游 `LICENSE.md`：仓库整体 GPLv3 only，但 `terminal-view` / `terminal-emulator` 两个模块是**例外**，来自 jackpal/Android-Terminal-Emulator（Apache-2.0），其源头为 Android 开源项目 AOSP |
| 许可副本 | 仓库根目录 `licenses/Apache-2.0.txt` |
| 声明位置 | 仓库根 `NOTICE.md` 第三节、随包 `assets/oss-licenses.txt` |

## 引入范围

`src/main/java/com/termux/terminal/` 下**除下列两个文件外**的全部 Java 源码：

* `TerminalEmulator.java`、`TerminalBuffer.java`、`TerminalRow.java`、`TerminalOutput.java`、
  `TextStyle.java`、`WcWidth.java`、`TerminalColors.java`、`TerminalColorScheme.java`、
  `ByteQueue.java`、`Logger.java`、`AndroidUtils.java`、`KeyHandler.java`、
  `TerminalBitmap.java`、`TerminalSixel.java`、`ITermImage.java`、`TerminalSessionClient.java`

**未引入**：

* `JNI.java` 与 `src/main/jni/*.c`（原生 pty）—— 本项目的终端会话与 pty 由自有的 Rust 核心
  （`crates/bshell-core`）负责，Kotlin 侧只收发字节；
* 上游 `TerminalSession.java` —— 被**改写**成不含 JNI/pty 的替身（见下）。

## 对本模块的修改（依 Apache-2.0 第 4 条声明）

只有一个文件：`com/termux/terminal/TerminalSession.java`

1. 去掉全部 JNI 与原生 pty 逻辑（子进程创建、读线程、SIGKILL、fd 反射等）；
2. 只保留 `TerminalView` 真正调用的公开面（`getEmulator` / `updateSize` / `write` /
   `writeCodePoint`），并新增本项目需要的 `appendRemoteBytes(byte[])` 与 `Host` 回调
   （发输入、报告尺寸变化、报告标题）；
3. `writeCodePoint` 的 UTF-8 编码规则与上游逐字一致；标题/剪贴板/响铃/颜色回调语义不变。

该文件头部有同样的声明，便于单独查看。

## 怎么更新到更新的上游版本

1. 下载上游：`https://codeload.github.com/termux/termux-app/zip/refs/heads/master`
2. 记录新 commit（`https://api.github.com/repos/termux/termux-app/commits/master`）；
3. 覆盖 `src/main/java/com/termux/terminal/`（**保留本项目的 `TerminalSession.java`**，
   并再次确认上游新版本里 `TerminalView` 对 session 的调用面没有扩大 —— 用
   `grep -o "mTermSession\.[A-Za-z]*" TerminalView.java | sort -u` 核对）；
4. 同步更新本文件、仓库根 `NOTICE.md` 第三节与 `assets/oss-licenses.txt` 里的 commit 号。
