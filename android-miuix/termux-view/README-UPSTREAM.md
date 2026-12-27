# 上游来源与许可（termux-view）

本模块的 Java 源码与资源**直接来自 Termux 项目**，不是本项目自研。

| 项 | 值 |
|---|---|
| 来源仓库 | <https://github.com/termux/termux-app> |
| 上游模块 | `terminal-view` |
| 上游版本 | commit `8629e632fcb95da272221be327db653fb24befe9`（2026-09-26） |
| 许可 | **Apache-2.0** |
| 许可依据 | 上游 `LICENSE.md`：仓库整体 GPLv3 only，但 `terminal-view` / `terminal-emulator` 两个模块是**例外**，来自 jackpal/Android-Terminal-Emulator（Apache-2.0），其源头为 Android 开源项目 AOSP |
| 许可副本 | 仓库根目录 `licenses/Apache-2.0.txt` |
| 声明位置 | 仓库根 `NOTICE.md` 第三节、随包 `assets/oss-licenses.txt` |

## 引入范围

* `src/main/java/com/termux/view/`：`TerminalView.java`、`TerminalRenderer.java`、
  `TerminalViewClient.java`、`GestureAndScaleRecognizer.java`、
  `support/PopupWindowCompatGingerbread.java`、
  `textselection/{CursorController,TextSelectionCursorController,TextSelectionHandleView}.java`
* `src/main/res/`：`drawable/text_select_handle_*_material.xml`、`values/strings.xml`
* `src/main/AndroidManifest.xml`

## 对本模块的修改（依 Apache-2.0 第 4 条声明）

**只有一处文件**：`com/termux/view/TerminalView.java`。改动共四小处，全部围绕同一件事
—— **"折行提示符不能只剩后半截"**（用户反复报："反复拖动终端后提示符里的路径消失"）。
每处代码里都有 `★ BSH 修改` 注释，便于与上游对比。

1. `doScroll(...)`：上游原本允许手指拖动把视图滚进回滚历史
   （`setTopRow(Math.min(0, Math.max(-rows, mTopRow ± 1)))`）；本项目改成**拖动不再翻历史**。
   * 原因：往下拖会让内容整体下移，提示符第一行（含路径 `:/storage/.../BluetoothShell`）
     被挤出屏幕上沿，而"拉回底部"只在有新输出时才发生（`onScreenUpdated`）。
   * 历史仍完整保留在回滚缓冲里；以后要做"翻历史"入口，必须是**显式**的
     （不能是"随手一拖就没了提示符"）。
   * 2026-10-05 第二轮：`setTopRow(0)` → `setTopRow(alignToLogicalLineStart(0))`
     （见第 3 点：**"底部"并不等于"逻辑行起点"**）。
2. `onScreenUpdated(boolean)`：原来只在 `mTopRow != 0` 时拉回底部；现在**每次输出都吸附**
   到逻辑行起点（`alignToLogicalLineStart(0)`），并且不再要求在 `mTopRow != 0` 时才做 ——
   因为用户抱怨的正是 `mTopRow == 0`（停在底部）却看不到路径那一种。
   选字/`autoScrollDisabled` 分支（`skipScrolling`）保持上游原样不动（选字时不该跳视图）。
3. 新增私有方法 `alignToLogicalLineStart(int)`：把视图顶行吸附到"逻辑行起点"。
   * 判据（可判定）：**屏幕顶行上面那一行不得是折行续行** ——
     即 `topRow - 1` 那行的 `mLineWrap` 必须是 `false`；是 `true` 就往上收一行。
   * 坐标用 Termux 的**外部行**：`0` = 屏幕第一行，历史是负数
     （`TerminalBuffer.externalToInternalRow()` 的越界检查就是 `-hist .. mScreenRows-1`，
     渲染器也是 `for (row = topRow; row < topRow + mRows; row++)`）。
   * 为什么需要：实测 43 列 × 52px 字号下，提示符
     `127|:/storage/emulated/0/Download/BluetoothShell $ ` 会折成两行
     （第一行 43 字符恰好填满），屏幕只要滚动一行，第一行就停在屏幕上沿之外。
4. `setTopRow(int, boolean)`：把顶行**夹到合法区间 `[-hist, 0]`**。
   * 原因：`mEmulator.setTopRow()` 会把顶行缓存在仿真器里，而 `updateSize()`
     在每次尺寸变化时会把它复活（"Restore cached top row value …" 那一段）——
     缓存里躺着一个越界的旧负值，键盘一个来回之后视图就会自己滚上去。

其余源码与资源（含 `terminal-emulator` 整个模块）保持上游原样 ✓

> 补充（2026-10-05 第二轮，崩溃取证）：`TerminalBuffer.externalToInternalRow()` 在
> `externalRow` 越界时会抛 `IllegalArgumentException`（消息形如
> `extRow=44, mScreenRows=12, mActiveTranscriptRows=34`）。
> 应用侧的接线层若按"绝对行号"（`hist + cursorRow`）去调它，**一定**会踩到。
> 应用侧那处（`MiuixTerminal.ensureCursorLineStartVisible`）已在本轮改成同一套外部行坐标，
> 并加了 `onFailure` 日志（此前被 `runCatching` 静默吞掉，是"修了三次还在"的直接原因）。


终端与本项目的接线放在应用侧（`android-miuix/app/.../miuix/term/`）：

* `BshTerminalViewClient.kt` 实现上游的 `TerminalViewClient`（剪贴板、缩放、返回键映射等）；
* `BshTerminalSession.kt` 把上游 `TerminalSession` 与本项目的会话层接起来
  （远端输出 → `appendRemoteBytes`，输入 → `SessionLink` 发 STDIN，尺寸 → 发 RESIZE）。

之所以能不改上游 `TerminalView` 就用起来：它只通过四个方法与会话交互 ——
`getEmulator()` / `updateSize(...)` / `write(byte[],int,int)` / `writeCodePoint(boolean,int)`，
这四条在 `termux-emulator` 的替身 `TerminalSession` 里都实现了。

## 怎么更新到更新的上游版本

1. 下载上游 zip 并记录新 commit（见 `termux-emulator/README-UPSTREAM.md` 的同名小节）；
2. 覆盖 `src/main/java/com/termux/view/`、`src/main/res/` 与 `AndroidManifest.xml`；
3. 核对上游 `TerminalView` 是否新增了对 `TerminalSession` 的方法调用（上文的 grep 命令），
   若有新增，补到替身 `TerminalSession` 里；
4. 同步更新本文件、仓库根 `NOTICE.md` 与 `assets/oss-licenses.txt` 的 commit 号。
