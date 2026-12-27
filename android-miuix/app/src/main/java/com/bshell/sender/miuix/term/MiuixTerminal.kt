/*
 * 本文件是本项目（bsh_miuix）自己的接线代码，不是 Termux 的源码。
 * 它把 Termux 的 terminal-view / terminal-emulator（Apache-2.0，来源见仓库根 NOTICE.md 第三节）
 * 接到本项目的会话层上：
 *
 *   远端字节 → appendRemoteBytes() → TerminalSession(Termux) → TerminalEmulator → TerminalView 画出来
 *   键盘/功能键 → shell.sendRaw() → 本项目的 ShellLink → 执行端
 *   尺寸变化 → TerminalView.updateSize() → TerminalEmulator.resize()（Termux 的重排）
 *            → Host.onResize() → shell.sendResize() 告诉执行端
 */
package com.bshell.sender.miuix.term

import android.content.ClipboardManager
import android.content.Context
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.inputmethod.InputMethodManager
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.bshell.sender.R
import com.termux.terminal.BshRowFlags
import com.termux.terminal.TerminalColors
import com.termux.terminal.TerminalSession
import com.termux.terminal.TerminalSessionClient
import com.termux.terminal.TextStyle
import com.termux.view.TerminalView
import com.termux.view.TerminalViewClient
import kotlin.math.abs
import com.bshell.sender.miuix.session.TerminalSession as ShellSession

/**
 * 终端页的**唯一**门面：Termux 的 View 与 Session，加上本项目的接线。
 *
 * 为什么要这么一层 ✗：Termux 的 `TerminalView` 只认它自己的 `TerminalSession`
 * （只用到 `getEmulator` / `updateSize` / `write` / `writeCodePoint` 四个方法 ✓），
 * 而本项目的 pty 在 Rust 侧、由 [ShellSession] 管收发 ✓ —— 这一层就是把两者对上 ✓。
 *
 * 旧的自研终端（`com.bshell.sender.TerminalView`）在第 132 轮被本类取代：
 * 缩放重排一直是补丁摞补丁（§30–§35），而 Termux 的 `TerminalBuffer.resize()` 是成熟实现 ✓。
 */
class MiuixTerminal(
    private val context: Context,
    private val shell: ShellSession,
) : TerminalSession.Host, TerminalViewClient, TerminalSessionClient {

    /** 上游的终端视图（自带绘制、选区、长按菜单、捏合缩放、光标闪烁）。 */
    val view: TerminalView = TerminalView(context, null)

    /** 上游的会话：持有 `TerminalEmulator`，我们只借它收发字节与重排。 */
    val session: TerminalSession = TerminalSession(TRANSCRIPT_ROWS, this)

    /**
     * 功能键行里 CTRL / ALT 的三态（用户 2026-10-05 要的）。
     *
     * * [OFF] 关闭 —— 普通颜色 ✓
     * * [ONCE] **单次**：只管下一个键 ✓ 用完自动灭（琥珀色表示已武装 ✓）
     * * [LOCKED] **锁定**：管后面所有键 ✓ 再点一次回 [OFF]（变色 + ✓ 表示锁住 ✓）
     *
     * 点一次就是"关闭 → 单次 → 锁定 → 关闭"这样循环 ✓
     * 上游 `TerminalView` 只知道"这个修饰键按没按下"✗ 所以 [ONCE] 和 [LOCKED]
     * 对它是同一个答案（都算按下 ✓），两者的差别由我们自己在发完一个键之后处理 ✓
     */
    enum class KeyLock { OFF, ONCE, LOCKED }

    var ctrlLock by mutableStateOf(KeyLock.OFF)
        private set
    var altLock by mutableStateOf(KeyLock.OFF)
        private set

    /** 功能键行点一下 CTRL / ALT 走这里（三态循环 ✓）。 */
    fun cycleCtrl() {
        ctrlLock = ctrlLock.next()
    }

    fun cycleAlt() {
        altLock = altLock.next()
    }

    /** 断开连接后把功能键恢复原样（用户 2026-10-05 要的 ✓）。 */
    fun resetModifiers() {
        ctrlLock = KeyLock.OFF
        altLock = KeyLock.OFF
    }

    private fun KeyLock.next(): KeyLock = when (this) {
        KeyLock.OFF -> KeyLock.ONCE
        KeyLock.ONCE -> KeyLock.LOCKED
        KeyLock.LOCKED -> KeyLock.OFF
    }

    /** 远端是否开着鼠标上报（功能键行那颗「鼠标」按钮据此显示按下态）。 */
    var mouseReporting by mutableStateOf(false)
        private set

    /** 当前字号（像素）。旧自研 View 的 `textSizePx` 由这里接过来。 */
    var textSizePx: Float = shell.savedTextSizePx()
        private set

    /** 终端里有没有焦点（Compose 用它决定显示输入框还是「用输入框」按钮）。 */
    var focused by mutableStateOf(false)

    /**
     * 屏幕上有没有内容（见 [screenHasContent] ✓）。
     *
     * 每次 [resetEmulator]（新会话 / 切会话 / 补喂回放前的清屏 ✓）归零 ✓，
     * 任何一次 [appendRemoteBytes] 有字节进来就置真 ✓。
     */
    private var screenHasContent = false

    /**
     * ★ 2026-10-06（会话/历史功能）：**暂停**"强制拉回提示符"。
     *
     * 默认 `false` ⇒ **既有行为一字不改** ✓（[ensureCursorLineStartVisible] 第一行的那个判断
     * 为假时直接往下走，和加这个字段之前完全一样 ✓）。
     *
     * 什么时候置 true ✗：会话/历史覆盖层打开期间 ✓（见 `SessionCenter.setOverlayOpen` ✓）——
     * 那个覆盖层里用户正是在**回看历史** ✓，而"每一拍都拉回光标逻辑行"会把视图一直按住 ✗
     * （抬手 + 每次新输出 + 退出选字 + resize 都会触发 ✓）。
     * 关掉覆盖层立刻恢复 ✓。
     *
     * ⚠️ **不改**那个函数本身的判据 ✗ —— 它修的是"提示符路径消失"（§36.15–§36.21 ✓
     * 三轮真机复现换来的 ✓），动它等于把那三个 bug 放回来 ✓。
     */
    var promptClampPaused: Boolean = false

    private var cols = 80
    private var rows = 24

    /** 上一次真正应用到渲染器的**整数**字号（避免重复重建 renderer ✓）。 */
    private var lastFontPx: Int = -1

    /** 手势落地用的 Handler（主线程 ✓；沿用本项目"Handler + removeCallbacks"的既有写法 ✓）。 */
    private val settleHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private val settleRunnable = Runnable { settleNow() }

    /** 手势期间**扣住**发往远端的 RESIZE（见 [applyTextSize] 与 [settleNow] 的注释 ✓）。 */
    private var gestureSettling = false

    /** 诊断用：这一轮捏合走了几格（只在 TRACE 打开时累加 ✓）。 */
    private var notchCount = 0

    init {
        session.initializeEmulator(80, 24, DEFAULT_CELL_WIDTH_PX, DEFAULT_CELL_HEIGHT_PX)
        session.setHost(this)
        view.setTerminalViewClient(this)
        view.setTextSize(textSizePx.toInt())
        lastFontPx = textSizePx.toInt()
        view.attachSession(session)
        // 光标闪烁：与上游 app 一样，交给它自己的闪烁器 ✓
        view.setTerminalCursorBlinkerRate(CURSOR_BLINK_RATE_MS)
        view.setTerminalCursorBlinkerState(true, true)
        // ★ 底色必须我们自己设 ✗（用户截图：终端页整片全白、字都快看不见了）
        // 原因：上游 TerminalRenderer 只画**单元格**的背景 ✗，从不铺满整块画布
        // （只有反显模式下才 drawColor 一次 ✓ 见 TerminalRenderer.render 开头）；
        // 而 TerminalView 自己又不设背景 ✗ → 透出 Compose 的白底 ✗ 白字白底 ✓
        // Termux 官方 app 也是在 Activity 里自己 `setBackgroundColor(...)` ✓ 同一个道理。
        applyColorScheme()
        // ★ 可聚焦 + 触摸模式可聚焦：上游 TerminalView **不设这两项** ✗
        //   不设的后果（实测截图）：点终端一点反应都没有 —— 焦点拿不到、输入法更不会弹 ✗
        //   （Termux 官方 app 也是在 Activity 里自己 setFocusable 的 ✓）
        view.isFocusable = true
        view.isFocusableInTouchMode = true
        // 焦点变化要反映到 Compose（"焦点在终端里 → 收起输入框"那条逻辑要用）
        view.setOnFocusChangeListener { _, hasFocus -> focused = hasFocus }
        // ★ 手指离开后把"滚过头 / 没得滚"的位置收回来 ✗
        //   （用户 2026-10-05 报："拖两下路径又没有了" ✓）
        //
        //   为什么需要 ✗：上游的滚动是**内容整体位移** ✓ ——
        //   往下拖 = 翻历史 ✓ → 最新的提示符（含路径 ✓）被推到屏幕**下沿之外** ✗✓；
        //   而"拉回底部"只在**有新输出**时才发生（`onScreenUpdated` ✓）✗
        //   → 拖完停手，路径就一直看不见 ✓ = 用户看到的现象 ✓
        //
        //   判据很保守 ✓：**只有当"屏幕之上没有任何历史行"时才强制回底部** ✓ ——
        //   那种情况下内容本来就全在屏幕上 ✓ 拖动毫无意义 ✓ 收回来不会打断正常阅读 ✓；
        //   真有历史可翻时**不干预** ✓（那是终端的正常功能 ✓ 仍由上游管 ✓）
        view.setOnTouchListener { _, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    // ★ 临时诊断：手指抬起**那一刻**（clamp 还没跑）视图在哪 ✓
                    if (TRACE) {
                        val emu = session.getEmulator()
                        android.util.Log.i(
                            TRACE_TAG,
                            "touchUp top=${view.topRow} hist=${emu?.screen?.activeTranscriptRows} " +
                                "curRow=${emu?.cursorRow} selecting=${view.isSelectingText}",
                        )
                        traceViewport("touchUp")
                    }
                    // 抬手之后**惯性滑动还在跑** ✗ 而且它的 scroller 是上游私有的 ✓
                    // 外面没有 API 能叫停它（查过：`mScroller` 私有 ✓ 没有任何公开的 stop ✓）
                    // → 所以多补几次检查 ✓ 等它自己跑完，最后一次收回才是最终状态 ✓
                    for (delay in SCROLL_CLAMP_DELAYS_MS) {
                        view.postDelayed({ clampScrollIfNothingToScroll() }, delay)
                    }
                }
            }
            false // 不消费：手势照常交给终端 ✓
        }
        view.post { view.updateSize() }
    }

    /**
     * 手指离开终端后：**把视图拉回底部** ✓（用户 2026-10-05 报："拖两下路径又没有了" ✓）
     *
     * 现象与机制（对着用户截图核过 ✓）：往下拖 = 翻历史 ✓ → 内容整体**下移** ✓ →
     * 提示符的第一行（含路径 `:/storage/…/BluetoothShell` ✓）被挤出屏幕**上沿** ✗✓
     * → 屏幕上只剩 `hShell $ p` 这种后半截 ✓ 看着就像"字被吃了" ✓
     *
     * 上游只在**有新输出**时才拉回底部（`onScreenUpdated` ✓ `TerminalView.java:485-494` ✓）✗
     * → 拖完停手就一直停在半截 ✓
     *
     * 取舍（明确记下来 ✓）：这条改动等于**关掉了"用手指翻历史"** ✗ ——
     * 因为用户两次反馈的都是"路径不见了" ✓ 而终端的常态是"看着提示符干活" ✓
     * 选中文字时**不干预** ✓（那是明确的阅读/复制意图 ✓ `isSelectingText()` ✓）
     * 以后若要回来看历史 ✓ 我另开一个不会藏提示符的入口 ✓（比如功能键行加一颗"翻历史"✓）
     */
    private fun clampScrollIfNothingToScroll() {
        // §36.17：改成"保证光标那条逻辑行完整可见" ✓ —— 见下面的函数 ✓
        ensureCursorLineStartVisible()
    }

    /**
     * 把视图滚到"**光标那条逻辑行完整可见**"的位置 ✓
     *
     * 用户 2026-10-05 报："反复拖动终端后提示符里的路径消失" ✗
     * （§36.15 堵掉了"拖动把视图滚走" ✓ 但用户说还在 ✗ —— 这一轮找到了另一条路 ✓）
     *
     * 真凶 ✗：屏幕**变矮**时（键盘弹起 ✓ 或字号变大 ✓）仿真器自己会把顶部的行顶进回滚历史 ✓ ——
     * 提示符在窄屏下折成两行 ✓ 第一行（含路径 `:/storage/…/BluetoothShell` ✓）
     * 就这样进了历史 ✓ 而视图 `topRow = 0`（停在底部 ✓）只画当前屏幕 ✗
     * → **路径确实不在屏幕上** ✓ 而上一轮把拖动一堵 ✗ 就再也翻不出来了 ✗✗
     *
     * 所以正确做法不是"禁止滚动" ✗ 而是"**自动滚到看得见整条逻辑行**" ✓：
     * 从光标所在行**往上**走 ✓ 只要上面那行是"折行"的 ✓ 就说明它续到下一行 ✓ 继续往上 ✓
     * 走到逻辑行起点为止 ✓ 再把视图顶到那个位置 ✓（`topRow` 只取 0 或负数 ✓）
     *
     * 这个不变量很硬 ✓：**提示符永远是完整的一条** ✓ 路径不会只剩半截 ✓
     * 也不需要用户为了看提示符去翻页 ✓（那本来就不该是用户的事 ✗）
     */
    private fun ensureCursorLineStartVisible() {
        // ★ 会话/历史覆盖层打开期间**暂停**它 ✗（见 [promptClampPaused] 的注释 ✓）
        //   默认 false ⇒ 下面一行不生效 ✓ 既有行为不变 ✓
        if (promptClampPaused) return
        val emulator = session.getEmulator() ?: return
        if (view.isSelectingText) {
            if (TRACE) android.util.Log.i(TRACE_TAG, "clamp skip: 正在选字")
            return // 正在选字：别抢视图 ✓
        }
        // ★ 这一整段**绝不能把 App 弄崩** ✗ ——
        //   2026-10-05 实测崩过一次 ✓ 崩溃栈就在下面 `externalToInternalRow` 那行：
        //   `IllegalArgumentException: extRow=42, mScreenRows=10, mActiveTranscriptRows=34`
        //   行号是"先读值、再用值"算出来的 ✓ 中间只要发生一次重排/清屏 ✓ 算出来就会越界 ✓
        //   而这是**渲染辅助** ✗ 崩掉等于"拖动两下终端整个没了" ✗✗
        runCatching {
            val screen = emulator.screen
            val rowsInHistory = screen.activeTranscriptRows
            val screenRows = emulator.mRows
            val currentTop = view.topRow

            // ★★ 坐标是 Termux 的**外部行** ✓：**0 = 屏幕第一行** ✓ 历史行是负数 [-hist, -1] ✓
            //    依据（两处都是这套坐标 ✓）：
            //      * `TerminalBuffer.externalToInternalRow()` 的注释与越界检查：
            //        `-mActiveTranscriptRows to mScreenRows-1` ✓
            //      * 渲染器 `TerminalRenderer.render()`：`for (row = topRow; row < topRow + mRows; row++)`
            //        —— **屏幕第 0 行就是外部行 `topRow`** ✓ 所以 `topRow` 的合法区间也是 [-hist, 0] ✓
            //
            //    ✗ 2026-10-05 第二轮实测：初版在这里多加了 `rowsInHistory`（把两套坐标混用 ✗）——
            //      于是 hist>0 时 `externalToInternalRow(lineStart-1)` 必然越界抛异常 ✓
            //      而 §36.18 的 `runCatching` 把它吞了 ✓ → **整个修复静默失效** ✓
            //      （实测日志：`clamp EXCEPTION: extRow=44, mScreenRows=12, mActiveTranscriptRows=34`
            //        栈顶 `TerminalBuffer.externalToInternalRow:243` ← `MiuixTerminal.kt:256` ✓
            //        44 = hist(34) + top(0) + cursorRow(11) - 1 ✓ 偏差正好是 hist ✓）
            //      同时 `valid()` 也跟着整体偏移 ✓ 校验形同虚设（45 < 34+12 = 46 ✓ 放行 ✗）
            var lineStart = emulator.cursorRow
            fun valid(row: Int) = row >= -rowsInHistory && row < screenRows
            if (!valid(lineStart)) return@runCatching

            var guard = 0
            while (lineStart > -rowsInHistory && guard++ < LOGICAL_LINE_WALK_LIMIT) {
                if (!valid(lineStart - 1)) break
                val above = screen.allocateFullLineIfNecessary(screen.externalToInternalRow(lineStart - 1))
                if (!BshRowFlags.isLineWrapped(above)) break
                lineStart--
            }
            // 视图顶行 = 逻辑行起点**本身** ✓（`topRow` 与外部行同区间：[-hist, 0] ✓）
            // ★ B 类修复（§36.21 第三轮）：这里必须"**先归到 0 再吸附**" ✗ 不能"在当前值上吸附" ✗
            //   —— 上游 `alignToLogicalLineStart(0)` 是从 0 往上走的 ✓ 只能把 0 收成负数 ✓，
            //   一旦 `topRow` 已经是 `-5` 这种（选字分支 `setTopRow(mTopRow - rowShift)` 攒出来的 ✓
            //   再加上 `updateSize()` 从仿真器缓存里复活 ✓）它**收不回来** ✗ ⇒ 提示符整条不见 ✗
            //   下面这行的 `coerceIn(-hist, 0)` 正是"归到 0"✓（光标行起点 ≥ 0 时结果就是 0 ✓）
            var desiredTop = lineStart.coerceIn(-rowsInHistory, 0)
            // ② 再把**视图顶行**也吸附到它那条逻辑行的起点 ✓
            //    （判据 v1："视图顶行上面那一行不得是折行续行" ✓ —— 让每一拍之后都成立 ✓）
            var guard2 = 0
            while (desiredTop > -rowsInHistory && guard2++ < LOGICAL_LINE_WALK_LIMIT) {
                if (!valid(desiredTop - 1)) break
                val above = screen.allocateFullLineIfNecessary(screen.externalToInternalRow(desiredTop - 1))
                if (!BshRowFlags.isLineWrapped(above)) break
                desiredTop--
            }
            // ★ 诊断（TRACE 关着时是空操作 ✓）
            if (TRACE) {
                traceClamp(rowsInHistory, screenRows, emulator.cursorRow, currentTop, lineStart, desiredTop, guard)
            }
            if (desiredTop != currentTop) {
                view.setTopRow(desiredTop)
                // `setTopRow` 自己**不重绘** ✗（上游 `doScroll` 里也是
                // `if (!awakenScrollBars()) invalidate();` ✓ 同一个道理 ✓）
                view.invalidate()
            }
            // ★ 每一次对齐动作之后都判一次据 ✓（"通过/违规"计数就是从这里来的 ✓）
            traceViewport("clamp")
        }.onFailure {
            // ★ 绝不再静默吞 ✗ —— "修了三次还在"的直接原因就是它被 `runCatching` 吞了 ✓
            //   坐标改对之后这条理论上不该再出现 ✓ 留着当哨兵 ✓（error 级、不刷屏 ✓）
            android.util.Log.e(TRACE_TAG, "ensureCursorLineStartVisible failed", it)
        }
    }

    /**
     * ★ 诊断：**视口对齐 dump** ✓（TRACE 关着时是空操作 ✓）
     *
     * 判据（可判定 ✓ 不靠肉眼）：**视图顶行上面那一行不得是折行续行** ✓
     * —— 即 `topRow-1` 那行的 `mLineWrap` 必须是 false ✓
     * （是 true 就说明屏幕第一行是某条逻辑行的后半截 ✗ 提示符就会只剩后半截 ✗）
     *
     * ⚠️ 不要拿 `transcriptText`（trace 里的 `rowN|` ✓）当"两行都在屏上"的证据 ✗ ——
     * 它会把折行拼成一行、还会 trim 掉屏顶空行 ✓（上一轮就是被它带偏的 ✓）
     */
    private fun traceClamp(
        hist: Int,
        screenRows: Int,
        cursorRow: Int,
        topBefore: Int,
        lineStart: Int,
        desiredTop: Int,
        walk: Int,
    ) {
        val emu = session.getEmulator() ?: return
        val screen = emu.screen
        val finalTop = desiredTop
        android.util.Log.i(
            TRACE_TAG,
            "clamp hist=$hist rows=$screenRows curRow=$cursorRow topBefore=$topBefore " +
                "lineStart=$lineStart desiredTop=$desiredTop walk=$walk",
        )
        // 判据只需要"顶行 + 它上面那一行" ✓ 再带两行上下文 ✓
        val from = maxOf(-hist, finalTop - 2)
        val to = minOf(screenRows - 1, finalTop + 2)
        for (r in from..to) {
            val row = runCatching {
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(r))
            }.getOrNull() ?: continue
            val text = runCatching { String(row.mText, 0, row.getSpaceUsed()) }.getOrNull().orEmpty()
            val mark = when (r) {
                finalTop - 1 -> "  <== 顶行上面那行（必须 wrap=false）"
                finalTop -> "  <== 视图顶行"
                else -> ""
            }
            android.util.Log.i(
                TRACE_TAG,
                "  ext$r wrap=${BshRowFlags.isLineWrapped(row)}$mark |${text.trimEnd()}|",
            )
        }
    }

    // ------------------------------------------------------------------
    // 给 Compose 用的那几个（保持旧自研 View 的 API 形状，页面不用大改）
    // ------------------------------------------------------------------

    fun sendBytes(bytes: ByteArray) {
        // 走 onInput：功能键行发的字节也要经过 Ctrl-D 提示那段 ✓（单一出口 ✓）
        onInput(bytes)
    }

    /** 让终端交出焦点（Compose 那边「用输入框」按钮用）。 */
    fun clearFocus() = view.clearFocus()

    /** 转发到 View 的 post（会话层在"视图还没挂上时补发尺寸"那条路上要用）。 */
    fun post(action: () -> Unit) {
        view.post { action() }
    }

    fun terminalCols(): Int = cols

    fun terminalRows(): Int = rows

    /** 视图是不是已经有真实尺寸了（会话建立时要用它决定 HELLO 里报多少列）。 */
    fun hasRealSize(): Boolean = view.width > 0 && view.height > 0

    /**
     * 改字号。
     *
     * @param gesture true = 捏合来的：**先只本地生效** ✓
     *   远端 RESIZE 与持久化都等手势落地时**一次性**做 ✓（见 [settleNow] 的注释）
     *
     * 两个"不要"都是踩过的坑 ✗：
     * * **不要**在 `view.setTextSize()` 后面再调 `view.updateSize()` ✗ ——
     *   上游 `setTextSize(int)` 内部**自己就会**重建渲染器并调 `updateSize()`
     *   （`TerminalView.java:515-518` ✓），多调一次是白干一遍 ✓
     * * **不要**每次触摸事件都写 SharedPreferences ✗ —— 一次捏合能写上百次 ✓
     *   （旧实现就是每次 `shell.setZoomTextSize(...)` ✓ 见 §36.12 的根因表 ✓）
     */
    private fun applyTextSize(px: Float, gesture: Boolean) {
        if (!px.isFinite()) return
        val clamped = px.coerceIn(MIN_TEXT_SIZE_PX, MAX_TEXT_SIZE_PX)
        // 没变就不折腾（顶到 MIN/MAX 还在捏时走这里 ✓）
        if (abs(clamped - textSizePx) < 0.01f) return
        textSizePx = clamped

        // ★ 2026-10-05 第三轮（§36.21）：**所有**字号变化都走"停手后合并成一条 RESIZE" ✓
        //   —— 原来只有捏合（gesture=true）走这条路 ✗，`A+`/`A-`/`setTextSize` 是**一次一条** ✓
        //   为什么必须合并 ✗（真机确定性复现 ✓，见 §36.21）：
        //   远端 bash/readline 收到 SIGWINCH 后**只重画提示符的最后一行** ✓
        //   （实测远端字节：`<CR>othShell $ ` ✓ 长度正好 = 提示符 47 字符 − 新列数 ✓），
        //   而那一下 `<CR>+尾巴` 是写在**本地光标所在行**上的 ✓。
        //   连续改字号时"本地重排"与"远端重画"交错 ✓ 尾巴就会落到**提示符首行**（含路径 ✓）上
        //   ⇒ **首行被整行覆盖掉** ✗（不是滚走 ✗ 是真没了 ✗）⇒ 之后本地怎么对齐都救不回 ✗✗
        //   复现：43 列（提示符折两行）+ 16 连击 A+ ⇒ 屏幕只剩 `oothShell $ ` ✗
        //   合并之后远端只被通知一次 ✓ 只重画一次 ✓ 落在末行 ✓ 路径完好 ✓
        gestureSettling = true
        settleHandler.removeCallbacks(settleRunnable)
        settleHandler.postDelayed(settleRunnable, SETTLE_DELAY_MS)

        val asInt = clamped.toInt()
        if (asInt != lastFontPx) {
            lastFontPx = asInt
            // 上游在这里面重建 renderer + 本地重排（`updateSize()` ✓），别再补一次 ✓
            val t0 = android.os.SystemClock.elapsedRealtime()
            view.setTextSize(asInt)
            if (TRACE) {
                notchCount++
                Log.i(
                    TRACE_TAG,
                    "zoom notch=$notchCount gesture=$gesture font=${asInt}px ${cols}x$rows " +
                        "cost=${android.os.SystemClock.elapsedRealtime() - t0}ms",
                )
            }
        }

        // ★ B 类修复（§36.21）：本地字号/重排是即时的 ✓ 但"整条提示符可见"必须**每一拍**都核对 ✓
        //   （不再是"只有新输出 / 只有抬手"才对齐 ✗）
        //   顺带说明"为什么要拉回底部"✗：上游 `GestureDetector` 会把手指位移累加 ✓
        //   （`mScrollRemainder` ✓ `TerminalView.java:180-183` ✓），几下抖动就够滚一行 ✓
        //   而"拉回底部"原来只在**有新输出**时发生（`onScreenUpdated` ✓）✗ ⇒ 停手就一直半截 ✗
        ensureCursorLineStartVisible()
    }

    /** 按像素设置字号（本地立即生效 ✓ 远端 RESIZE 走"停手后合并"✓ 见 [applyTextSize]）。 */
    fun setTextSize(px: Float) = applyTextSize(px, gesture = false)

    /** `A+` / `A-`：步进 ✓（本地立即 ✓ 远端 RESIZE 合并 ✓ 见 [applyTextSize]）。 */
    fun zoomBy(delta: Float) = applyTextSize(textSizePx + delta, gesture = false)

    /**
     * 手势/字号落地：把这一轮的**结果**一次性交出去 ✓
     *
     * 为什么必须延后 ✗：远端**每收到一条 RESIZE 就重画一次提示符** ✓ ——
     * 而它那一下重画**只画提示符的最后一行** ✓；连续发过去就会和本地重排交错 ✓
     * 尾巴落到含路径的首行上就把它**覆盖掉** ✗（§36.21 真机复现 ✓）。
     * 本地字号与本地重排是即时的 ✓（视觉反馈不受影响 ✓），
     * 远端只在**停手之后**被通知一次 ✓（一次 SIGWINCH ✓ 一次重画 ✓ 落在末行 ✓ 无害 ✓）
     */
    private fun settleNow() {
        settleHandler.removeCallbacks(settleRunnable)
        gestureSettling = false
        shell.setZoomTextSize(textSizePx)   // 持久化：一次 ✓
        shell.sendResize(cols, rows)        // 远端：一条 ✓
        traceZoom("settle ${textSizePx.toInt()}px ${cols}x$rows")
        // ★ 落地之后再核对一次"整条提示符可见" ✓
        //   远端收到这条 RESIZE 会重画提示符末行 ✓ 内容/光标都可能动 ✓ 所以等它画完再看一眼 ✓
        view.post { ensureCursorLineStartVisible() }
    }

    /** 诊断：捏合每格的代价（TRACE 关着时是空操作 ✓）。 */
    private fun traceZoom(message: String) {
        if (!TRACE) return
        Log.i(TRACE_TAG, "zoom $message")
    }

    /** 把剪贴板内容送进去（远端开了括号粘贴时由仿真器自己包 `ESC[200~`）。 */
    fun pasteFromClipboard() {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
        val text = cm.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)
            ?.coerceToText(context)?.toString().orEmpty()
        if (text.isEmpty()) return
        val emu = session.getEmulator()
        if (emu != null) emu.paste(text) else shell.sendRaw(text.toByteArray(Charsets.UTF_8))
    }

    fun isMouseReporting(): Boolean = session.getEmulator()?.isMouseTrackingActive() ?: false

    /** 逃生出口：远端程序崩了就没人发关闭序列，本地直接把鼠标上报关掉。 */
    fun disableMouseReporting() {
        shell.sendRaw("\u001b[?1000l\u001b[?1002l\u001b[?1003l\u001b[?1006l".toByteArray(Charsets.UTF_8))
        mouseReporting = false
    }

    /**
     * 新会话（重连、切换身份后）：把上一场的东西清干净。
     *
     * 两步都要做，缺一不可 ✗（实测踩过）：
     *   1. `session.reset()` 只复位**解析状态与模式** ✗ —— 上游实现里它**不清屏** ✗
     *      （查过 TerminalEmulator.reset()：改的是转义状态/边距/颜色/标志位）；
     *   2. 所以还要显式喂一条清屏序列：`2J` 擦屏幕、`3J` 连回滚历史一起擦、`H` 回左上角。
     * 只做第 1 步的现象：新会话连上了，屏幕上却还挂着上一场的「=== 已断开 ===」✗
     */
    fun resetEmulator() {
        session.reset()
        session.appendRemoteBytes(CLEAR_SCREEN_SEQUENCE.toByteArray(Charsets.UTF_8))
        // ★ 屏幕现在是空的 ✓ —— 记下来，好让"横幅要不要清屏"这件事有判据 ✓
        //   （2026-10-06 真机缺陷第六次：横幅那次清屏把**刚补喂进去的回放**擦掉了 ✗
        //    见 [screenHasContent] ✓）
        screenHasContent = false
        // ★ 粘滞的 CTRL / ALT 也一起清掉 ✗（用户 2026-10-05 报"打不进字"的可能元凶之一 ✓）
        //   它们亮着的时候，打的字会被当成控制码发出去 ✗ ——
        //   最典型的是 `d` 变成 Ctrl-D：**远端 shell 直接 EOF 退出** ✓
        //   （执行端日志里那条 `pty shell session ended, code=0` 就是这么来的 ✓）
        //   然后自动重连 ✗ 若修饰键还留着 ✓ 新会话继续"打不进字" ✓ → 死循环 ✓
        resetModifiers()
        ctrlDHinted = false
        // 新会话也从底部开始看 ✓（上一场可能被滚到半截 ✓ 同一类问题 ✓）
        ensureCursorLineStartVisible()
        // 断开/换会话时别留悬挂的手势落地回调 ✓（新会话的尺寸由握手那条路报 ✓）
        settleHandler.removeCallbacks(settleRunnable)
        gestureSettling = false
        // ★ 让输入法**重建输入连接** ✗（用户 2026-10-05 报：断开重连之后键盘能弹出来，
        //   但打字一个字符都进不去 ✓）
        //   重连时我们换了会话、清了仿真器 ✓，但 IME 那边**还攥着上一场的
        //   InputConnection** ✗ —— 字符提交到一个已经失效的连接上 ✓ 表现就是"打字没反应" ✓
        //   `restartInput` 正是"告诉系统我的输入状态变了、请重建连接"的那支 API ✓
        restartInput()
        view.onScreenUpdated()
    }

    /** 让输入法丢开旧的输入连接、按当前状态重建一根（见 [resetEmulator] 的注释）。 */
    private fun restartInput() {
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager ?: return
        imm.restartInput(view)
    }

    // ------------------------------------------------------------------
    // 远端 → 本地
    // ------------------------------------------------------------------

    /** 收到远端输出。**必须在主线程调用**（本项目的会话层已经在 main.post 里调它）。 */
    fun appendRemoteBytes(bytes: ByteArray) {
        // ★ 临时诊断：把远端发来的字节转义后打出来 ✓（判"是远端少发了"还是"本地弄丢了"）
        if (TRACE) traceRemoteBytes(bytes)
        if (bytes.isNotEmpty()) screenHasContent = true
        session.appendRemoteBytes(bytes)
    }

    /**
     * 屏幕上**现在有没有内容** ✓（2026-10-06 真机缺陷第六次的判据）。
     *
     * 为什么需要它 ✗：横幅以前无条件清屏（`resetEmulator` ✓）——
     * 而"附回旧会话"时，断线期间的回放可能**已经**被补喂进仿真器了 ✓（视图刚挂上那条路 ✓），
     * 那一下清屏就把整屏 tick 擦掉 ✓ 之后没有任何步骤把它画回来 ✗
     * （后续回放块都是 `clear=skip` ✓ 因为"第一块"已经被补喂那一步用掉了 ✓）。
     *
     * 语义：**只在"从上次清屏到现在一个字节都没喂过"时为 false** ✓ ——
     * 所有喂入路径最终都走 [appendRemoteBytes] ✓（远端输出、本地系统消息、回放、补喂 ✓），
     * 而 [resetEmulator] 会把它归零 ✓。于是横幅可以据此做决定：
     * 屏幕是空的才清（擦行编辑器的碎字 ✓），已经有东西就**只追加、绝不清** ✓。
     */
    fun screenHasContent(): Boolean = screenHasContent

    /** ★ 临时诊断：远端字节的可读形式（TRACE=false 时是空操作 ✓）。 */
    private fun traceRemoteBytes(bytes: ByteArray) {
        val sb = StringBuilder()
        for (b in bytes) {
            val c = b.toInt() and 0xFF
            when (c) {
                0x1B -> sb.append("<ESC>")
                0x0D -> sb.append("<CR>")
                0x0A -> sb.append("<LF>")
                0x07 -> sb.append("<BEL>")
                0x08 -> sb.append("<BS>")
                else -> if (c in 0x20..0x7E) sb.append(c.toChar()) else sb.append('<').append(String.format("%02X", c)).append('>')
            }
            if (sb.length > 700) {
                sb.append("…(truncated)")
                break
            }
        }
        android.util.Log.i(TRACE_TAG, "RX ${bytes.size}B |$sb|")
    }

    // ------------------------------------------------------------------
    // TerminalSession.Host：本类交给上游 TerminalSession 的三个回调
    // ------------------------------------------------------------------

    override fun onInput(data: ByteArray) {
        // Ctrl-D 的本地提示（真正"不退出"是执行端 shell 的 `set -o ignoreeof` 保证的 ✓
        // 见 crates/bshell-core/src/session.rs 里写环境脚本那段 ✓）
        if (data.any { it == CTRL_D }) hintCtrlDOnce()
        shell.sendRaw(data)
        // ★ 单次修饰键：**这一个键用完了**就灭 ✓（锁定态不动 ✓）——用户 2026-10-05 要的 ✓
        //   放在"发完之后"而不是"发之前"✓：发出去的这一下必须带着修饰 ✓
        if (ctrlLock == KeyLock.ONCE) ctrlLock = KeyLock.OFF
        if (altLock == KeyLock.ONCE) altLock = KeyLock.OFF
    }

    /**
     * 第一次按下 Ctrl-D 时给一句中文提示 ✓（同一个会话里只提一次 ✗ 免得刷屏 ✓）
     *
     * 为什么客户端只是"提示"而不是"拦截" ✗：
     * 我们分不清当前是"解释器在等命令"（该拦住 ✓）还是"`cat`/`python` 在读输入"
     * （必须放行 ✓）—— 所以字节照发不误 ✓，由 shell 的 `ignoreeof` 决定要不要退出 ✓
     */
    private fun hintCtrlDOnce() {
        if (ctrlDHinted) return
        ctrlDHinted = true
        view.post {
            android.widget.Toast
                .makeText(context, R.string.term_hint_ctrl_d, android.widget.Toast.LENGTH_LONG)
                .show()
        }
    }

    override fun onResize(columns: Int, rows: Int, cellWidthPixels: Int, cellHeightPixels: Int) {
        cols = columns
        this.rows = rows
        // 手势期间**扣住** ✗：远端每收到一条 RESIZE 就重画一次提示符 ✓
        // 捏合中发过去只会让内容来回跳（"不跟手"）✓ 等落地时一次性发最终尺寸 ✓
        if (!gestureSettling) shell.sendResize(columns, rows)
        // ★ 尺寸一变就核对一次"整条逻辑行可见" ✓
        //   用户报的"路径消失"就是在这条路上发生的 ✗：键盘弹起 → 屏幕变矮 →
        //   仿真器把提示符的第一行（含路径）顶进回滚历史 ✓ 而视图停在底部看不到它 ✗
        //   这里 `post` 一下（等这次重排画完 ✓）再滚到逻辑行起点 ✓
        view.post { ensureCursorLineStartVisible() }
        traceViewport("resize ${columns}x$rows")
        traceCursorRows("resize ${columns}x$rows")
        traceScreenIfEnabled("resize ${columns}x$rows")
    }

    /**
     * ★ 诊断：重排（resize）之后，**光标到底落在哪一行** + 它上下两行的原始内容/折行标志 ✓
     *
     * 为什么单列这一项 ✗：远端 bash/readline 在收到 SIGWINCH 之后**只重画提示符的最后一行**
     * （实测远端字节：`<CR>hShell $ ` ✓ 长度正好是"提示符 47 字符 − 新列数" ✓）——
     * 而那个 `<CR>+尾巴` 是写在**本地光标所在行**上的 ✓：
     *   * 光标在提示符**末行** → 尾巴盖住末行 ✓ 首行（含路径）留着 ✓ 无碍 ✓
     *   * 光标在提示符**首行** → 尾巴**盖掉首行** ✗ 路径就这么没了 ✗（本地怎么对齐都救不回 ✗）
     * ⇒ 所以"重排后光标行"是这条链路的**唯一可判定量** ✓
     */
    private fun traceCursorRows(reason: String) {
        if (!TRACE) return
        val emu = session.getEmulator() ?: return
        val screen = emu.screen
        val hist = screen.activeTranscriptRows
        android.util.Log.i(
            TRACE_TAG,
            "CUR[$reason] col=${emu.cursorCol} row=${emu.cursorRow} rows=${emu.mRows} hist=$hist top=${view.topRow}",
        )
        for (r in (emu.cursorRow - 2)..(emu.cursorRow + 1)) {
            val row = runCatching {
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(r))
            }.getOrNull()
            if (row == null) {
                android.util.Log.i(TRACE_TAG, "    cur$r <无此行>")
            } else {
                val text = runCatching { String(row.mText, 0, row.getSpaceUsed()) }.getOrNull().orEmpty()
                val mark = if (r == emu.cursorRow) "  <== 光标行" else ""
                android.util.Log.i(
                    TRACE_TAG,
                    "    cur$r wrap=${BshRowFlags.isLineWrapped(row)}$mark |${text.trimEnd()}|",
                )
            }
        }
    }

    override fun onTitle(title: String?) = Unit

    // ------------------------------------------------------------------
    // TerminalSessionClient：终端/剪贴板/响铃等回调
    // ------------------------------------------------------------------

    override fun onTextChanged(changedSession: TerminalSession) {
        // ★ 临时诊断：远端有新输出时，视图在被 `onScreenUpdated()` 拉回底部**之前**在哪 ✓
        if (TRACE) {
            val emu = session.getEmulator()
            android.util.Log.i(
                TRACE_TAG,
                "onTextChanged topBefore=${view.topRow} hist=${emu?.screen?.activeTranscriptRows} " +
                    "curRow=${emu?.cursorRow} rows=${emu?.mRows}",
            )
        }
        view.onScreenUpdated()
        mouseReporting = isMouseReporting()
        // ★ B 类修复（§36.21）：**每一次输出之后都主动归位** ✓
        //   原来是"只靠上游 `onScreenUpdated` 的 `alignToLogicalLineStart(0)`" ✗ ——
        //   那个函数是从 `0` 往上吸附的 ✓ **只能把 0 收成 -1** ✗，
        //   一旦 `topRow` 已经是 `-5` 这种"滚进历史"的负值（选字分支会 `setTopRow(mTopRow - rowShift)` ✓
        //   而 `updateSize()` 还会从仿真器缓存里把它复活 ✓）它**永远收不回来** ✗ ⇒ 提示符整条不见 ✗
        //   这里补的 `ensureCursorLineStartVisible()` 是"**先归到 0 再吸附**" ✓
        //   （光标行起点 ≥ 0 时 `desiredTop` 就是 0 ✓）⇒ 负值必被拉回 ✓
        if (!view.isSelectingText) ensureCursorLineStartVisible()
        traceViewport("textChanged")
        traceScreenIfEnabled(null)
    }

    override fun onTitleChanged(changedSession: TerminalSession) = Unit

    override fun onSessionFinished(finishedSession: TerminalSession) = Unit

    override fun onCopyTextToClipboard(session: TerminalSession, text: String) {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
        cm.setPrimaryClip(android.content.ClipData.newPlainText("bsh", text))
    }

    override fun onPasteTextFromClipboard(session: TerminalSession?) {
        pasteFromClipboard()
    }

    override fun onBell(session: TerminalSession) = Unit

    override fun onColorsChanged(session: TerminalSession) {
        applyColorScheme()
        view.onScreenUpdated()
    }

    /**
     * 把终端底色同步成仿真器配色方案里的背景色。
     *
     * 见 init 里那段注释：上游渲染器不铺满画布 ✓，底色得由宿主设 ✓。
     * 取值用 `TerminalColors.COLOR_SCHEME`（默认配色：白字 `0xffffffff` / 黑底 `0xff000000` ✓），
     * 与本项目原先自研终端的观感一致 ✓。
     */
    private fun applyColorScheme() {
        val bg = TerminalColors.COLOR_SCHEME.mDefaultColors[TextStyle.COLOR_INDEX_BACKGROUND]
        view.setBackgroundColor(bg)
    }

    override fun onTerminalCursorStateChange(state: Boolean) = Unit

    override fun setTerminalShellPid(session: TerminalSession, pid: Int) = Unit

    override fun getTerminalCursorStyle(): Int? = CURSOR_STYLE_BLOCK

    // ------------------------------------------------------------------
    // TerminalViewClient：上游 View 问我们的那些问题
    // ------------------------------------------------------------------

    /**
     * 捏合缩放（双指 ✓ 单指是滚动 ✗ 见 `GestureAndScaleRecognizer` 的 `ignoreMultitouch`）。
     *
     * ★★ 这里传进来的 `scale` 是**本次手势开始以来的累计倍数** ✗✗ ——
     * 上游先 `mScaleFactor *= scale`（`TerminalView.java:191` ✓ 初值 1.f 在 :73 ✓）
     * 再把 `mScaleFactor` 交给我们 ✓，并且**把返回值写回 `mScaleFactor`**（:192 ✓）。
     *
     * 所以旧写法 `textSizePx * scale` + `return scale` 是**双重错误** ✗：
     * ① 拿累计值去乘当前字号 → 每帧再乘一次 → 字号瞬间跑飞（捏一下直接顶到 MAX ✓）
     * ② 永不返回 1.0f → 累计因子无界增长 ✓
     * 两者叠加 = 每个触摸事件都触发一次整屏重排 ✓ = 用户报的"卡顿 + 不跟手" ✓
     *
     * 正确做法（Termux 官方 app 同款 ✓）：死区内**什么都不做**、继续累计 ✓；
     * 跨过死区就走一格字号，并**返回 1.0f 复位累计因子** ✓
     */
    override fun onScale(scale: Float): Float {
        if (scale > SCALE_NOTCH_UP) {
            applyTextSize(textSizePx + TEXT_SIZE_STEP_PX, gesture = true)
            return 1.0f
        }
        if (scale < SCALE_NOTCH_DOWN) {
            applyTextSize(textSizePx - TEXT_SIZE_STEP_PX, gesture = true)
            return 1.0f
        }
        // 死区内：只是把累计因子还回去 ✓ 零开销 ✓（"双指拖动"但没怎么捏时走这里 ✓）
        return scale
    }

    override fun onSingleTapUp(e: MotionEvent) {
        // 点一下终端：给焦点 + 弹出输入法（与旧自研 View 的行为一致 ✓）
        showKeyboard()
    }

    /**
     * 让终端拿到焦点并弹出软键盘。
     *
     * 为什么要延后补一次 ✗：部分 ROM 在"刚拿到焦点"的同一次调用里 `showSoftInput` 会失败
     * （实测：点了没反应 ✓）—— 旧自研 View 当年也是补一次才稳 ✓ 这里照做 ✓
     */
    fun showKeyboard() {
        if (!view.isFocused) view.requestFocus()
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager ?: return
        // 已经"有焦点但打不进字"的时候（重连后的典型症状 ✓），光 showSoftInput 没用 ✗ ——
        // 先把输入连接重建一次 ✓ 再请求显示 ✓
        if (view.isFocused) imm.restartInput(view)
        imm.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT)
        view.postDelayed({ imm.showSoftInput(view, InputMethodManager.SHOW_IMPLICIT) }, 120)
    }

    override fun shouldBackButtonBeMappedToEscape(): Boolean = false

    /**
     * **返回 false** ✗ —— 这一项直接决定手机会弹哪个输入法（用户 2026-10-05 报
     * "调用的键盘是手机的安全键盘，不方便" ✓）
     *
     * 上游 `TerminalView.onCreateInputConnection` 分两条路：
     *   * 返回 **true** → `inputType = TYPE_TEXT_VARIATION_VISIBLE_PASSWORD | NO_SUGGESTIONS`
     *     —— 它是为了压掉联想/自动更正 ✓ 但小米 / 鸿蒙看到**密码类**字段就切「安全键盘」✗
     *     （没有剪贴板、没有中文候选 ✓ 对终端非常难用 ✗）
     *   * 返回 **false** → `inputType = TYPE_NULL` ✓ 上游自己的注释写着它是
     *     "the most correct input type and avoids issues with other hacks" ✓
     *
     * 我们选后者 ✓，而且这是**有实证的**：本项目换 Termux 之前的自研终端
     * （`android/app/.../TerminalView.kt`）用的正是 `InputType.TYPE_NULL`
     * 自己实现 `commitText` ✓ —— 中文输入在那版上是正常的 ✓ 与上游这条路径一致 ✓
     */
    override fun shouldEnforceCharBasedInput(): Boolean = false

    override fun shouldUseCtrlSpaceWorkaround(): Boolean = true

    override fun isTerminalViewSelected(): Boolean = true

    /**
     * 选字模式的开/关通知（上游 `startTextSelectionMode` / `stopTextSelectionMode` 各调一次 ✓）。
     *
     * ★ 2026-10-05 第三轮：这里原本是空实现 ✗ —— 而它正是"**退出选字的那一刻**"唯一的回调 ✓。
     *   背景：选字期间上游会**停在原地不动**（`onScreenUpdated` 走 `isSelectingText` 分支 ✓
     *   只做 `setTopRow(mTopRow - rowShift)` 保持画面静止 ✓），而我们的
     *   `ensureCursorLineStartVisible()` 又会**主动跳过** ✓ ⇒ 选字期间视图**永远不会被对齐** ✗。
     *   退出选字之后**没有任何事件**会补做对齐 ✗（下一节输出不会 ✓ 因为那时可能已经不在选字了，
     *   但"只剩后半截"是**内容被顶进历史**造成的 ✓ 光看顶行 wrap 是吸不回来的）⇒ 半截状态一直挂着 ✗
     *   —— 这就是"路径消失"改三次还在的**第二条确定性路径** ✓
     */
    override fun copyModeChanged(copyMode: Boolean) {
        if (TRACE) {
            android.util.Log.i(TRACE_TAG, "copyModeChanged copyMode=$copyMode")
            traceViewport(if (copyMode) "选字开始" else "选字结束")
        }
        // ★ A 类修复（只在新输出时才对齐 ✗ → 退出选字的**这一拍**也补一次 ✓）：
        //   选字期间上游 `onScreenUpdated` 走 `isSelectingText` 分支 ✓ 我们的对齐又主动跳过 ✓
        //   ⇒ 选字那段时间里视图**完全没有保护** ✗，而"半截"状态就在那段时间里产生 ✓
        //   退出选字（`copyModeChanged(false)` ✓ 上游 `stopTextSelectionMode` 必调 ✓）就是唯一的时机 ✓
        if (!copyMode) ensureCursorLineStartVisible()
    }

    override fun onKeyDown(keyCode: Int, e: KeyEvent, session: TerminalSession): Boolean = false

    override fun onKeyUp(keyCode: Int, e: KeyEvent): Boolean = false

    override fun onLongPress(event: MotionEvent): Boolean = false

    override fun readControlKey(): Boolean = ctrlLock != KeyLock.OFF

    override fun readAltKey(): Boolean = altLock != KeyLock.OFF

    override fun readShiftKey(): Boolean = false

    override fun readFnKey(): Boolean = false

    override fun onCodePoint(codePoint: Int, ctrlDown: Boolean, session: TerminalSession): Boolean = false

    override fun onEmulatorSet() = Unit

    // ------------------------------------------------------------------
    // 日志（上游会把它的内部日志转给我们）
    // ------------------------------------------------------------------

    override fun logError(tag: String, message: String) {
        Log.e(tag, message)
    }

    override fun logWarn(tag: String, message: String) {
        Log.w(tag, message)
    }

    override fun logInfo(tag: String, message: String) {
        Log.i(tag, message)
    }

    override fun logDebug(tag: String, message: String) {
        Log.d(tag, message)
    }

    override fun logVerbose(tag: String, message: String) {
        Log.v(tag, message)
    }

    override fun logStackTraceWithMessage(tag: String, message: String, e: Exception) {
        Log.e(tag, message, e)
    }

    override fun logStackTrace(tag: String, e: Exception) {
        Log.e(tag, "stack", e)
    }

    // ------------------------------------------------------------------
    // 诊断：把屏幕内容打成文本（本会话里我看不到截图，这是唯一的证据来源）
    //
    // 格式与旧自研 View 的 trace 保持一致：rowN|内容|，宽字符/不可见字符画成 `.`，
    // 空格画成 `_`。tag 仍是 BshTermTrace，`adb logcat -d -s BshTermTrace` 直接读。
    // ------------------------------------------------------------------

    private var lastTraceAt = 0L

    /** 判据计数（TRACE 关着时不累加也没有意义 ✓）。 */
    private var vpPass = 0
    private var vpViol = 0

    /** Ctrl-D 的中文提示是不是已经提过了（每个会话只提一次 ✗）。 */
    private var ctrlDHinted = false

    private fun traceScreenIfEnabled(reason: String?) {
        if (!TRACE) return
        val now = android.os.SystemClock.elapsedRealtime()
        if (reason == null && now - lastTraceAt < TRACE_MIN_INTERVAL_MS) return
        lastTraceAt = now
        val emu = session.getEmulator() ?: return
        // 用上游现成的 getTranscriptText()：它把「回滚历史 + 当前屏幕」按行拼成文本，
        // 正是我需要的文本级证据（本会话看不到截图，只能靠这个判对错）。
        val text = runCatching { emu.screen.transcriptText }.getOrNull() ?: return
        val lines = text.split('\n')
        Log.i(
            TRACE_TAG,
            "--- screen ${cols}x$rows cur=${emu.cursorCol},${emu.cursorRow}" +
                (reason?.let { " ($it)" } ?: "") + " lines=${lines.size}" +
                // ★ 关键诊断（用户 2026-10-05 报"反复拖动路径还在消失"）：
                //   topRow = 视图的滚动位置 ✓（0 = 底部 ✓ 负数 = 滚进了历史 ✗）
                //   hist   = 屏幕**之上**还有多少行历史 ✓
                //   这两项能区分两种完全不同的病 ✓：
                //     ① topRow != 0  → 视图被滚走了 ✓（显示位置的问题）
                //     ② topRow == 0 但路径不在屏幕上 → 提示符那行**被顶进历史**了 ✗
                //        （屏幕太小 / 字号太大时，仿真器自己把首行推进回滚 ✓ 显示位置没错 ✓）
                " topRow=${view.topRow} hist=${emu.screen.activeTranscriptRows}",
        )
        val from = maxOf(0, lines.size - TRACE_MAX_ROWS)
        for (i in from until lines.size) {
            Log.i(TRACE_TAG, "row${i - from}|${lines[i].take(TRACE_MAX_COLS)}|")
        }
        traceRawScreen(reason ?: "text")
    }

    /**
     * ★ 临时诊断：把屏幕/历史里**原始的行**逐行打出来 ✓（不合并折行 ✓ 空行也打 ✓）
     *
     * 为什么要它 ✗：`transcriptText` 会把折行合并成一行 ✓，
     * 而"提示符第一行不见了"到底是"行没了"还是"行是空的"必须看原始行才能分辨 ✓。
     * 坐标用 Termux 的 external 约定（0 = 屏幕首行 ✓ 负数 = 历史 ✓），绝不越界 ✓。
     */
    private fun traceRawScreen(reason: String) {
        val emu = session.getEmulator() ?: return
        val screen = emu.screen
        val hist = screen.activeTranscriptRows
        val rows = emu.mRows
        Log.i(
            TRACE_TAG,
            "raw[$reason] ${cols}x$rows hist=$hist cur=${emu.cursorCol},${emu.cursorRow} " +
                "top=${view.topRow} selecting=${view.isSelectingText}",
        )
        val from = maxOf(-hist, -8)
        for (r in from until rows) {
            val row = runCatching {
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(r))
            }.getOrNull() ?: continue
            val text = runCatching { String(row.mText, 0, row.getSpaceUsed()) }.getOrNull().orEmpty()
            if (text.isBlank() && r != emu.cursorRow) {
                Log.i(TRACE_TAG, "  r$r wrap=${BshRowFlags.isLineWrapped(row)} <空行>")
            } else {
                Log.i(TRACE_TAG, "  r$r wrap=${BshRowFlags.isLineWrapped(row)} |${text.trimEnd()}|")
            }
        }
    }

    /**
     * ★ 诊断：把"视口是否违规"打成一行 ✓（TRACE 关着时是空操作 ✓）
     *
     * 两条判据（都可判定 ✓ 不靠肉眼 ✓）：
     *  * `v1`：视图顶行**上面那一行**不得是折行续行 ✓
     *    （`isLineWrapped(ext(top-1))` 为 true ⇒ 屏幕首行是某条逻辑行的后半截 ⇒ "提示符只剩后半截" ✗）
     *  * `v2`：光标那条逻辑行的**起点**必须落在可见区间内 ✓（`lineStart >= top` ✓）
     *    （不成立 ⇒ 含路径的提示符那条逻辑行整条都不在屏上 ⇒ 也是"路径消失" ✗）
     *
     * 顺带把顶行附近三行的**原始内容**打出来 ✓ —— 用来分辨"行被顶进历史"（上面几行 text 还在 ✓）
     * 与"行在缓冲区里丢了"（上面几行是空/别的行 ✗）这两种完全不同的病 ✓。
     */
    private fun traceViewport(reason: String) {
        if (!TRACE) return
        val emu = session.getEmulator() ?: return
        val screen = emu.screen
        val hist = screen.activeTranscriptRows
        val rows = emu.mRows
        val top = view.topRow
        val cur = emu.cursorRow
        var lineStart = cur
        var guard = 0
        while (lineStart > -hist && guard++ < LOGICAL_LINE_WALK_LIMIT) {
            if (lineStart - 1 < -hist) break
            val above = runCatching {
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(lineStart - 1))
            }.getOrNull() ?: break
            if (!BshRowFlags.isLineWrapped(above)) break
            lineStart--
        }
        val v1 = runCatching {
            val r = top - 1
            r >= -hist && BshRowFlags.isLineWrapped(
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(r)),
            )
        }.getOrDefault(false)
        val v2 = lineStart < top
        // ★ 新增判据（§36.21 第三轮）：**没在选字时，视图必须已经"归位"** ✓
        //   即 `topRow` 必须等于 `alignToLogicalLineStart(0)` ✓（从 0 往上吸附的结果 ✓）
        //   —— 不允许出现 `-N` 这种"滚进历史"的负值 ✗（B 类现场就是它 ✓）
        val alignedTop = runCatching {
            var t = 0
            var g = 0
            while (t > -hist && g++ < LOGICAL_LINE_WALK_LIMIT) {
                val above = t - 1
                if (above < -hist) break
                val row = screen.allocateFullLineIfNecessary(screen.externalToInternalRow(above))
                if (!BshRowFlags.isLineWrapped(row)) break
                t--
            }
            t
        }.getOrDefault(0)
        val v3 = !view.isSelectingText && top != alignedTop
        if (v1 || v2 || v3) vpViol++ else vpPass++
        android.util.Log.i(
            TRACE_TAG,
            "VP[$reason] top=$top hist=$hist rows=$rows cur=$cur lineStart=$lineStart " +
                "alignedTop=$alignedTop selecting=${view.isSelectingText} " +
                "v1(顶行是后半截)=$v1 v2(光标行起点不可见)=$v2 v3(未归位)=$v3 " +
                "| 判据 通过=$vpPass 违规=$vpViol",
        )
        for (r in (top - 2)..top) {
            val row = runCatching {
                screen.allocateFullLineIfNecessary(screen.externalToInternalRow(r))
            }.getOrNull()
            if (row == null) {
                android.util.Log.i(TRACE_TAG, "    ext$r <无此行> top-1=${top - 1} top=$top")
            } else {
                val text = runCatching { String(row.mText, 0, row.getSpaceUsed()) }.getOrNull().orEmpty()
                android.util.Log.i(TRACE_TAG, "    ext$r wrap=${BshRowFlags.isLineWrapped(row)} |${text.trimEnd()}|")
            }
        }
    }

    companion object {
        /** 回滚历史保留多少行（与旧自研 View 的 MAX_SCROLLBACK 一致）。 */
        private const val TRANSCRIPT_ROWS = 2000

        const val DEFAULT_TEXT_SIZE_PX = 30f
        const val MIN_TEXT_SIZE_PX = 20f
        const val MAX_TEXT_SIZE_PX = 64f
        const val TEXT_SIZE_STEP_PX = 2f

        /** 捏合死区：累计倍数落在 [0.90, 1.10] 内不动字号（与 Termux 官方一致 ✓）。 */
        private const val SCALE_NOTCH_UP = 1.10f
        private const val SCALE_NOTCH_DOWN = 0.90f

        /** 字号停下多久算"手势落地"（之后才持久化 + 发那一条 RESIZE ✓）。
         *
         *  ★ §36.21 从 180ms 提到 450ms ✗：180ms 时"250ms 一次的连击"每条都落地 ✓
         *  等于没合并 ✗；450ms 能把一串连击（人手连点约 200–300ms 一次 ✓）合并成**一条** RESIZE ✓
         *  —— 这正是 §36.21 那条"远端只重画末行 ⇒ 连击会覆盖掉提示符首行"的根治点 ✓
         */
        private const val SETTLE_DELAY_MS = 450L

        /** 抬手之后惯性滑动还要跑一会儿 ✓ 隔这么久再收一次滚动位置 ✓。 */
        private const val FLING_SETTLE_MS = 450L

        /** 收滚动位置的检查点（毫秒）：覆盖"惯性滑动跑完"的整个过程 ✓ 幂等、便宜 ✓。 */
        private val SCROLL_CLAMP_DELAYS_MS = longArrayOf(0L, 250L, 600L, 1200L, 2000L)

        /** 往上找逻辑行起点时最多走多少行（防御性上限）。 */
        private const val LOGICAL_LINE_WALK_LIMIT = 500

        private const val DEFAULT_CELL_WIDTH_PX = 8
        private const val DEFAULT_CELL_HEIGHT_PX = 16
        private const val CURSOR_BLINK_RATE_MS = 600

        /** `2J` 擦屏幕 + `3J` 擦回滚历史 + `H` 光标回左上角（新会话开始时用）。 */
        private const val CLEAR_SCREEN_SEQUENCE = "\u001b[2J\u001b[3J\u001b[H"

        /** 上游 `TerminalEmulator` 的光标样式常量（0=块状）。 */
        private const val CURSOR_STYLE_BLOCK = 0

        /** Ctrl-D（0x04）。提示符下它不再让 shell 退出（执行端 `set -o ignoreeof` ✓）。 */
        private const val CTRL_D: Byte = 0x04

        /**
         * 诊断开关：遇到终端画面问题时改成 true 重编 ✓
         *
         * **产物里必须是 false** ✗ —— 打开之后每次远端输出都会在
         * `getTranscriptText()` 上拼一遍整屏 + 回滚历史 ✓ 主线程上很贵 ✓
         * （旧自研 View 也是这个规矩："TRACE 已关回 false，产物 …" ✓）
         */
        private const val TRACE = false
        private const val TRACE_TAG = "BshTermTrace"
        private const val TRACE_MAX_ROWS = 30
        private const val TRACE_MAX_COLS = 120
        private const val TRACE_MIN_INTERVAL_MS = 400L
    }
}
