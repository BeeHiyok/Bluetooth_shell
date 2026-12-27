package com.bshell.sender

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Typeface
import android.os.SystemClock
import android.text.InputType
import android.util.AttributeSet
import android.util.Log
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min

/**
 * 一个终端模拟器视图。
 *
 * 它做三件事：
 *
 * 1. **解析**服务端发来的字节流里的 VT/ANSI 转义序列
 * 2. 维护一块**屏幕缓冲**（每格一个字符 + 颜色/属性）和一段回滚历史
 * 3. 把屏幕画出来，并把用户敲的键当成**原始字节**交给上层送进 PTY
 *
 * 为什么不能用 `TextView` 直接显示：PTY 的输出里带的是「光标移到第 3 行、
 * 清屏、切绿色」这类控制序列，而不是纯文本。终端程序（vim、top、进度条）
 * 全靠这些来排版，必须真的去解释它。
 *
 * 这一版支持：CSI 光标移动/定位、SGR（16 色 / 256 色 / 真彩 / 粗体 / 下划线 /
 * 反显）、ED/EL/ICH/DCH/IL/DL、滚动区（DECSTBM）、备用屏幕（`?1049` / `?47` /
 * `?1047`，`vim`、`less`、`top` 靠它）、鼠标上报（`?1000` / `?1002` / `?1003`
 * 加 SGR 编码 `?1006`）、回滚历史、窗口大小变化。
 *
 * 还没做：部分冷门 SGR 属性、双向文本、括号粘贴模式（`?2004`）。
 */
class TerminalView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
) : View(context, attrs) {

    // -----------------------------------------------------------------------
    // 屏幕模型
    // -----------------------------------------------------------------------

    /** 一格字符的显示属性。 */
    private class Cell {
        /**
         * 存的是 **Unicode 码点**而不是 `Char`：中文、emoji 都可能落在
         * 基本平面之外，需要用代理对表示，`Char` 存不下。
         */
        var cp: Int = ' '.code
        var fg: Int = DEFAULT_FG
        var bg: Int = DEFAULT_BG
        var bold = false
        var underline = false
        var reverse = false

        /**
         * 这一格是不是「宽字符的右半边」。
         *
         * 中日韩字符和大部分 emoji 在终端里占**两格**。左边那格存码点，
         * 右边这格标记成占位、不画东西。不算这个的话，shell/vim 按两格算宽度
         * 而本地只前进一格，光标位置就会越来越偏，中文一多整屏都是错位的。
         */
        var cont = false

        fun reset() {
            cp = ' '.code
            fg = DEFAULT_FG
            bg = DEFAULT_BG
            bold = false
            underline = false
            reverse = false
            cont = false
        }

        fun copyFrom(other: Cell) {
            cp = other.cp
            fg = other.fg
            bg = other.bg
            bold = other.bold
            underline = other.underline
            reverse = other.reverse
            cont = other.cont
        }
    }

    private var cols = 80
    private var rows = 24
    private var screen: Array<Array<Cell>> = emptyArray()
    private var blankLine: Array<Cell> = emptyArray()

    /** 回滚历史：主屏幕滚出去的整行。 */
    private val scrollback = ArrayDeque<Array<Cell>>()

    private var cursorX = 0
    private var cursorY = 0

    /**
     * 「延迟换行」标记（真终端里的 `do_wrap`，见 [putChar]）。
     *
     * 为真的时候 `cursorX` 停在**最后一格**上，下一个可打印字符才换行 ✓
     */
    private var pendingWrap = false

    /**
     * 「这一行是被**折行**续到下一行的」标记（第 125 轮加 ✗ 缩放重排要用）。
     *
     * `wrappedRow[y] == true` 表示第 `y` 行末尾没有换行符 ✗，它是被宽度挤下去的 ✓
     * —— 也就是「第 y 行 + 第 y+1 行……属于**同一个逻辑行**」✓
     *
     * 只有它能把一行行格子拼回逻辑行 ✓ 所以 [reflow] 全靠这个数组 ✓
     * 维护点只有两处（都在 [putChar] / [lineFeed] 里 ✓）：
     *   * 自动换行**离开**某行时 → 把那行标记为 true ✓
     *   * `lineFeed()` 落到新行时 → 把那行清成 false ✓（新行一定是新逻辑行 ✓）
     */
    private var wrappedRow = BooleanArray(0)

    /** 缩放 debounce（见 [setTextSize]）：这之前先别 reflow，等 mksh 的重画跑完 ✓ */
    private var resizeHoldUntil = 0L
    private val resizeSync = Runnable { syncSizeToView() }

    /** 当前 SGR 状态，新写入的字符继承它。 */
    private val pen = Cell()

    /** 保存/恢复光标（`ESC 7` / `ESC 8`，以及 `CSI s` / `CSI u`）。 */
    private var savedX = 0
    private var savedY = 0

    /** 解析器的中间状态：转义序列可能被拆包，必须跨 `feed` 保持。 */
    private var state = Parser.GROUND
    private var params = IntArray(16)
    private var paramCount = 0
    private var current = 0
    private var hasCurrent = false
    private var privateMarker = ' '
    private var intermediate = ' '

    /** 一屏滚动了多少行（回滚视图用）。0 = 贴着底部。 */
    private var scrollOffset = 0

    /**
     * 鼠标上报模式：0 = 关，1000 / 1002 / 1003 是 xterm 的三种跟踪模式。
     *
     * 远端程序（`vim` 的 `set mouse=a`、`tmux`、`htop`）打开它之后，
     * 触摸就要当成鼠标事件发过去，本地滚动让位——这是终端的标准行为。
     */
    private var mouseMode = 0

    /** 鼠标坐标是否用 SGR 扩展编码（`?1006`）。现代程序基本都用它。 */
    private var mouseSgr = false

    /**
     * 括号粘贴模式（`?2004`）。
     *
     * 远端打开后，粘贴的内容要用 `ESC[200~` … `ESC[201~` 包起来。
     * 这样 shell / vim 能分清「这是粘贴」还是「这是手打的」——
     * 不然往 vim 里粘一段带缩进的代码，自动缩进会一层层叠加，
     * shell 也会把粘贴内容里的换行当成回车立刻执行。
     */
    private var bracketedPaste = false

    /** 上一批输出里没解完的 UTF-8 字节（多字节字符被切包时会用到）。 */
    private var pendingBytes = ByteArray(0)

    // -----------------------------------------------------------------------
    // 选区
    // -----------------------------------------------------------------------

    /**
     * 选区用**流坐标**表示，不是屏幕坐标。
     *
     * 把「回滚历史 + 当前屏幕」看成一整条流，行号从 0 开始一路数下去。
     * 这样内容滚动、键盘弹出收起时，选中的还是原来那段文字，
     * 而不是「屏幕上第几行」那种会飘的东西。
     */
    private var selAnchorLine = -1
    private var selAnchorCol = 0
    private var selFocusLine = -1
    private var selFocusCol = 0

    private var selectionActive = false
    private var actionMode: android.view.ActionMode? = null

    /**
     * 正在拖哪个手柄：0 = 没拖，1 = 拖起点，2 = 拖终点。
     *
     * 有了手柄交互才说得清：**拖手柄 = 调选区，拖别处 = 翻页**。
     * 以前是「任何拖动都当扩展选区」，划一下屏幕就在改选区；再叠上长按被
     * 误触发时弹出的上下文操作栏（它会挤掉一块高度），屏幕上看着就是「漏字」。
     */
    private var draggingHandle = 0

    /**
     * 选区手柄。
     *
     * 形状照抄 Android / Termux 那个「水滴」：**尖端贴着文字**，下面一个圆头，
     * 一眼就能认出是选区手柄——比之前那个圆点强得多。
     *
     * 为什么不直接用系统图形：`android.R.drawable.text_select_handle_left_material`
     * 是 `@hide` 资源，公开 API 拿不到（Termux 是自己把 AOSP 那两个图形打包进
     * 它的 drawable 里的）。所以这里按同样的形状用 Path 画，尺寸自己控。
     */
    private inner class Handle(
        /** 尖端所在的 x（选区端点）。 */
        private val tipX: Float,
        /** 尖端所在的 y。 */
        private val tipY: Float,
        /** 水滴朝哪边偏：-1 圆心偏左，+1 偏右，0 居中。 */
        private val lean: Float,
    ) {
        private val bulb: Float = HANDLE_BULB_DP * resources.displayMetrics.density

        /**
         * 圆头的横向位置。
         *
         * **必须夹在视图内**：圆头是朝外张开的，选区从第 0 列开始时（终端里
         * 绝大部分行都是），默认位置会被推到左边界之外——只剩一丝露在外面，
         * 手指根本按不到，看起来就是「左边的手柄拖不动」。
         */
        private val bulbCx: Float
            get() {
                val w = width.toFloat().coerceAtLeast(1f)
                val margin = bulb + 2f
                val limit = (w - margin).coerceAtLeast(margin)
                return (tipX + lean * bulb * 0.55f).coerceIn(margin, limit)
            }

        /** 同理，纵向也别让圆头掉出下边界。 */
        private val bulbCy: Float
            get() {
                val h = height.toFloat().coerceAtLeast(1f)
                return (tipY + bulb * 1.55f).coerceAtMost((h - bulb - 2f).coerceAtLeast(bulb))
            }

        val bounds: android.graphics.Rect
            get() = android.graphics.Rect(
                (bulbCx - bulb).toInt(),
                tipY.toInt(),
                (bulbCx + bulb).toInt(),
                (bulbCy + bulb).toInt(),
            )

        fun draw(canvas: Canvas) {
            val cx = bulbCx
            val cy = bulbCy
            val path = android.graphics.Path()
            path.addCircle(cx, cy, bulb, android.graphics.Path.Direction.CW)
            // 圆头和尖端之间的三角形，与圆头重叠后并成水滴形。
            val half = bulb * 0.62f
            path.moveTo(cx - half, cy - bulb * 0.60f)
            path.lineTo(tipX, tipY)
            path.lineTo(cx + half, cy - bulb * 0.60f)
            path.close()
            bgPaint.color = HANDLE_FILL
            canvas.drawPath(path, bgPaint)
        }

        /** 命中判定。slop 放宽一点，手指不必精确压在尖端上。 */
        fun contains(x: Float, y: Float, slop: Float): Boolean {
            val b = bounds
            return x >= b.left - slop && x <= b.right + slop &&
                y >= b.top - slop && y <= b.bottom + slop
        }
    }

    /** 当前选区的两个手柄；没有选区时返回 null。 */
    private fun buildHandles(): Pair<Handle, Handle>? {
        val range = selectionRange() ?: return null
        val (first, last) = range
        val startCol = if (selAnchorLine <= selFocusLine) selAnchorCol else selFocusCol
        val endCol = if (selAnchorLine <= selFocusLine) selFocusCol else selAnchorCol
        // 尖端：起点落在选中首格左沿、终点落在末格右沿；纵向落在该行底部
        // ——和 Termux 的 getPointY(cy + 1) 一致，尖正好贴着文字下沿。
        // lean 让两个水滴向各自的外侧张开，短选区也不会糊在一起。
        return Handle(
            startCol * cellWidth,
            (rowOf(first) + 1) * cellHeight,
            -1f,
        ) to Handle(
            (endCol + 1) * cellWidth,
            (rowOf(last) + 1) * cellHeight,
            1f,
        )
    }

    /** 屏幕第 row 行对应的流行号。 */
    private fun streamLineOf(row: Int): Int = scrollback.size - scrollOffset + row

    /** 流行号对应的格子数组。 */
    private fun lineAt(absolute: Int): Array<Cell>? = when {
        absolute < 0 -> null
        absolute < scrollback.size -> scrollback.elementAt(absolute)
        else -> screen.getOrNull(absolute - scrollback.size)
    }

    /** 流行号在屏幕上的行（可能不在可视范围内）。 */
    private fun rowOf(absolute: Int): Int = absolute - (scrollback.size - scrollOffset)

    private fun selectionRange(): Pair<Int, Int>? {
        if (!selectionActive) return null
        return if (selAnchorLine < selFocusLine ||
            (selAnchorLine == selFocusLine && selAnchorCol <= selFocusCol)
        ) {
            selAnchorLine to selFocusLine
        } else {
            selFocusLine to selAnchorLine
        }
    }

    /** 某个格子是否落在选区内。 */
    private fun isSelected(absolute: Int, col: Int): Boolean {
        val range = selectionRange() ?: return false
        val (first, last) = range
        if (absolute < first || absolute > last) return false
        if (first == last) {
            val lo = minOf(selAnchorCol, selFocusCol)
            val hi = maxOf(selAnchorCol, selFocusCol)
            return col in lo..hi
        }
        return when (absolute) {
            first -> col >= if (selAnchorLine <= selFocusLine) selAnchorCol else selFocusCol
            last -> col <= if (selAnchorLine <= selFocusLine) selFocusCol else selAnchorCol
            else -> true
        }
    }

    /** 把选区里的文字取出来（每行去掉尾部空格）。 */
    fun selectedText(): String {
        val range = selectionRange() ?: return ""
        val (first, last) = range
        val out = StringBuilder()
        for (line in first..last) {
            val cells = lineAt(line) ?: continue
            val startCol = if (line == first) minOf(selAnchorCol, selFocusCol) else 0
            val endCol = (if (line == last) maxOf(selAnchorCol, selFocusCol) else cells.size - 1)
                .coerceAtMost(cells.size - 1)
            if (startCol > endCol) continue
            val sb = StringBuilder()
            for (c in startCol..endCol) {
                // 宽字符右半边是占位格，复制时跳过——不然复制出来的文字
                // 每个汉字后面都会多一个空格。
                if (cells[c].cont) continue
                sb.appendCodePoint(cells[c].cp)
            }
            out.append(sb.toString().trimEnd())
            if (line != last) out.append('\n')
        }
        return out.toString()
    }

    /** 开始一次选区（长按触发）。 */
    private fun startSelection(row: Int, col: Int) {
        val line = streamLineOf(row)
        val cells = lineAt(line) ?: return
        selAnchorLine = line
        selAnchorCol = col.coerceIn(0, cells.size - 1)
        selFocusLine = selAnchorLine
        selFocusCol = selAnchorCol
        selectionActive = true
        ensureActionMode()
        invalidate()
    }

    /**
     * 长按选中「手指下面那个词」。
     *
     * 点在字符上就选中它所在的连续非空白段；点在空白处（终端里大片都是空白）
     * 就选中整行有内容的部分——用户想复制的通常就是那条命令或那行输出，
     * 只选中一个空格是没有任何意义的。
     */
    private fun selectWordAt(row: Int, col: Int) {
        val line = streamLineOf(row)
        val cells = lineAt(line)
        if (cells == null || cells.isEmpty()) return
        val c = col.coerceIn(0, cells.size - 1)
        // 中文没有词边界，按「非空白 + 标点断开」来切就够用。
        // 标点也算边界：终端里的 `工作目录: /data/local/tmp` 该切成
        // 「工作目录」和「/data/local/tmp」，而不是连成一整段。
        // 宽字符的右半边占位格跟着左边那格一起算，不然词尾会缺一格。
        val wordy = { cell: Cell ->
            cell.cont || isWordCodePoint(cell.cp)
        }

        if (!wordy(cells[c])) {
            // 按在空白上：**就近选一个词**，而不是把整行都选上。
            //
            // 以前是「选中整行有内容的部分」，在终端里往往就是一大段
            // （`=== 已连接 ===` 这种整行），用户还得自己往回拖。
            // 现在的规则：先往左找最近的词，左边没有（顶到行首了）再往右找。
            val leftStart = (0 until c).lastOrNull { wordy(cells[it]) }
            val target = if (leftStart != null) {
                // 从左边最近的非空白格出发，取它所在的整个词。
                var end = leftStart
                while (end < cells.size - 1 && wordy(cells[end + 1])) end++
                var start = leftStart
                while (start > 0 && wordy(cells[start - 1])) start--
                start to end
            } else {
                val rightStart = (c until cells.size).firstOrNull { wordy(cells[it]) }
                if (rightStart == null) {
                    // 整行都是空白，退化成一个光标点。
                    startSelection(row, c)
                    return
                }
                var end = rightStart
                while (end < cells.size - 1 && wordy(cells[end + 1])) end++
                rightStart to end
            }
            selAnchorLine = line
            selAnchorCol = target.first
            selFocusLine = line
            selFocusCol = target.second
        } else {
            var start = c
            while (start > 0 && wordy(cells[start - 1])) start--
            var end = c
            while (end < cells.size - 1 && wordy(cells[end + 1])) end++
            selAnchorLine = line
            selAnchorCol = start
            selFocusLine = line
            selFocusCol = end
        }
        selectionActive = true
        ensureActionMode()
        invalidate()
    }

    /** 拖动时扩展选区。 */
    private fun extendSelection(row: Int, col: Int) {
        if (!selectionActive) return
        val line = streamLineOf(row)
        val cells = lineAt(line) ?: return
        selFocusLine = line
        selFocusCol = col.coerceIn(0, cells.size - 1)
        actionMode?.title = selectionTitle()
        invalidate()
    }

    /** 全选当前可见屏幕 + 回滚历史。 */
    fun selectAll() {
        if (scrollback.isEmpty() && screen.isEmpty()) return
        selAnchorLine = 0
        selAnchorCol = 0
        selFocusLine = scrollback.size + rows - 1
        selFocusCol = (cols - 1).coerceAtLeast(0)
        selectionActive = true
        ensureActionMode()
        actionMode?.title = selectionTitle()
        invalidate()
    }

    fun clearSelection() {
        if (!selectionActive) return
        selectionActive = false
        selAnchorLine = -1
        selFocusLine = -1
        actionMode?.finish()
        actionMode = null
        invalidate()
    }

    fun hasSelection(): Boolean = selectionActive

    private fun selectionTitle(): CharSequence =
        context.getString(R.string.menu_selection_count, selectedText().length)

    /**
     * 弹出上下文操作栏（复制 / 全选 / 粘贴）。
     *
     * **用浮动样式（`TYPE_FLOATING`）而不是默认的顶部固定条**：
     * 固定条会占掉屏幕顶部一整行，把整个界面连同终端一起往下推——
     * 每长按一次屏幕就跳一次，连续复制几段不同的文字非常难受。
     * 浮动条悬在内容上方，布局完全不动（Termux 用的也是这一种）。
     */
    private fun ensureActionMode() {
        if (actionMode != null) return

        val callback = object : android.view.ActionMode.Callback2() {
            override fun onCreateActionMode(mode: android.view.ActionMode, menu: android.view.Menu): Boolean {
                menu.add(android.view.Menu.NONE, MENU_COPY, 0, R.string.menu_copy)
                menu.add(android.view.Menu.NONE, MENU_SELECT_ALL, 1, R.string.menu_select_all)
                menu.add(android.view.Menu.NONE, MENU_PASTE, 2, R.string.key_paste)
                return true
            }

            override fun onPrepareActionMode(mode: android.view.ActionMode, menu: android.view.Menu) = false

            override fun onActionItemClicked(mode: android.view.ActionMode, item: android.view.MenuItem): Boolean {
                return when (item.itemId) {
                    MENU_COPY -> {
                        copySelection()
                        mode.finish()
                        true
                    }
                    MENU_SELECT_ALL -> {
                        selectAll()
                        true
                    }
                    MENU_PASTE -> {
                        pasteFromClipboard()
                        mode.finish()
                        true
                    }
                    else -> false
                }
            }

            override fun onDestroyActionMode(mode: android.view.ActionMode) {
                actionMode = null
                selectionActive = false
                selAnchorLine = -1
                selFocusLine = -1
                invalidate()
            }

            /**
             * 浮动条贴哪儿。给的是**本视图坐标系**里选区的外接矩形，
             * 系统会据此把菜单放在选区附近而不是屏幕正中。
             */
            override fun onGetContentRect(
                mode: android.view.ActionMode?,
                view: android.view.View?,
                outRect: android.graphics.Rect,
            ) {
                val range = selectionRange()
                if (range == null) {
                    outRect.set(0, 0, width, 0)
                    return
                }
                val (first, last) = range
                val startCol = if (selAnchorLine <= selFocusLine) selAnchorCol else selFocusCol
                val endCol = if (selAnchorLine <= selFocusLine) selFocusCol else selAnchorCol
                val top = (rowOf(first) * cellHeight).toInt()
                val bottom = ((rowOf(last) + 1) * cellHeight).toInt()
                outRect.set(
                    (startCol * cellWidth).toInt().coerceIn(0, width),
                    top.coerceIn(0, height),
                    ((endCol + 1) * cellWidth).toInt().coerceIn(0, width),
                    bottom.coerceIn(0, height),
                )
            }
        }

        actionMode = startActionMode(callback, android.view.ActionMode.TYPE_FLOATING)
        actionMode?.title = selectionTitle()
    }

    /** 把选中的文字放进系统剪贴板。 */
    fun copySelection(): Boolean {
        val text = selectedText()
        if (text.isEmpty()) return false
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE)
            as? android.content.ClipboardManager ?: return false
        clipboard.setPrimaryClip(android.content.ClipData.newPlainText("terminal", text))
        return true
    }

    /**
     * 滚动区（DECSTBM）：只有这个范围会滚动。
     *
     * `top`/`bottom` 都是 0 基、闭区间。默认是整个屏幕。
     * 全屏程序（`less`、`vim`）会把底部留一行做状态栏，只让上面那部分滚。
     */
    // -----------------------------------------------------------------------
    // 焦点与"回到光标行"（-m 版新增，供 Compose 侧的终端页调用）
    //
    // 用户反馈：点一下终端（焦点进去、键盘弹出）时，视图**不会**自动回到
    // 光标/提示符所在的那一行 ✗ —— 尤其是之前用手滑翻过历史之后，
    // 翻着翻着就不知道提示符跑哪去了 ✓
    //
    // 所以：焦点进来时把"手动回滚偏移"归零 = 回到实时画面（光标必然在可见区域内 ✓）
    // -----------------------------------------------------------------------

    /** 焦点变化回调（Compose 侧用它决定要不要隐藏"输入命令"那一行）。 */
    var onFocusChanged: ((Boolean) -> Unit)? = null

    /** 把视图拉回实时画面：清掉手动回滚偏移，光标那一行必然可见 ✓ */
    fun followTail() {
        scrollOffset = 0
        invalidate()
    }

    override fun onFocusChanged(focused: Boolean, direction: Int, previouslyFocusedRect: android.graphics.Rect?) {
        super.onFocusChanged(focused, direction, previouslyFocusedRect)
        if (focused) followTail()
        onFocusChanged?.invoke(focused)
    }
    private var scrollTop = 0
    private var scrollBottom = 23

    /**
     * 备用屏幕（`?1049` / `?47` / `?1047`）。
     *
     * `vim`、`less`、`top` 这类全屏程序会切到备用屏幕，退出时再切回来——
     * 这样它们画过的东西不会污染你原来的命令历史。非空就表示「现在在备用屏幕上」。
     */
    private var altScreen: Array<Array<Cell>>? = null
    private var mainScreen: Array<Array<Cell>>? = null
    private var mainCursorX = 0
    private var mainCursorY = 0

    // -----------------------------------------------------------------------
    // 绘制
    // -----------------------------------------------------------------------

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        typeface = Typeface.MONOSPACE
    }
    private val bgPaint = Paint()

    private var cellWidth = 1f
    private var cellHeight = 1f
    private var baseline = 1f

    // 诊断（见 companion 里的 TRACE）
    private val traceBuf = StringBuilder()
    private var traceBytes = 0
    private var traceLines = 0
    private var traceLastDump = 0

    /** 光标闪烁。 */
    private var cursorOn = true

    /**
     * 终端字号（像素）。**默认 30f** —— 和加缩放之前完全一样，观感不跳。
     *
     * 改它就等于缩放：格子尺寸跟着变、行列跟着变，最后走的是**同一条**
     * `syncSizeToView()` → `onResize` 通路，所以不需要为上层的 `RESIZE`
     * 写任何新逻辑，也不会绕过「光标跟着内容走」那套既有修复。
     */
    var textSizePx: Float = DEFAULT_TEXT_SIZE_PX
        private set

    /** 字号变化时回调（**捏合结束**才算一次），给上层存盘用。 */
    var onTextSizeChanged: ((Float) -> Unit)? = null

    /** 把按键送出去的回调；由 Activity 接到协议里的 STDIN。 */
    var onInput: ((ByteArray) -> Unit)? = null

    /** 终端尺寸变化时通知上层，去发 RESIZE。 */
    var onResize: ((Int, Int) -> Unit)? = null

    /**
     * 双指捏合缩放。**只认多指**，单指一概不碰——
     * 单指那套（上下滑翻历史、长按选字、轻点唤键盘）在 `onTouchEvent`
     * 里是手写的一长串状态机，插进来任何一路都会互相打架。
     */
    private val scaleDetector = ScaleGestureDetector(
        context,
        object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: ScaleGestureDetector): Boolean {
                val factor = detector.scaleFactor
                if (factor.isFinite() && factor > 0f) {
                    // 张开手指（factor > 1）→ 字变大，和所有看图/看字的应用一致
                    setTextSize(textSizePx * factor)
                }
                return true
            }

            override fun onScaleEnd(detector: ScaleGestureDetector) {
                // 只在松手时通知一次：拖动过程中每帧都写盘没必要
                onTextSizeChanged?.invoke(textSizePx)
            }
        },
    )

    /** 当前这一串触摸里出现过第二根手指（捏合中）。 */
    private var scaling = false

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        isClickable = true
        setBackgroundColor(DEFAULT_BG)
        paint.textSize = textSizePx
        measureCell()
        allocate(80, 24)
    }

    /**
     * 用「大写 M」量等宽字体的格子尺寸，比按 textSize 估算准确。
     *
     * 两处都要重量：视图尺寸变化（`onSizeChanged`）和**字号变化**（缩放）。
     * 提出来共用是必须的——如果两处各算一套，捏合之后格子和光标就会各算各的。
     */
    private fun measureCell() {
        val metrics = paint.fontMetrics
        cellWidth = paint.measureText("M").coerceAtLeast(1f)
        cellHeight = (metrics.descent - metrics.ascent + metrics.leading).coerceAtLeast(1f)
        baseline = -metrics.ascent
    }

    /**
     * 设置终端字号（像素），超出范围会被夹住。
     *
     * 这是缩放**唯一**的入口，功能键上的 `A-` / `A+` 也走它。
     */
    fun setTextSize(px: Float) {
        if (!px.isFinite()) return
        val clamped = px.coerceIn(MIN_TEXT_SIZE_PX, MAX_TEXT_SIZE_PX)
        if (abs(clamped - textSizePx) < 0.01f) return
        textSizePx = clamped
        paint.textSize = clamped
        measureCell()
        // ★ 缩放是**连续**触发的（一直按 A± / 捏合）✗ —— 每一下都立刻 reflow + 发 RESIZE，
        // 会跟 mksh 的 SIGWINCH 重画抢跑：它的重画是一串 `\r`+空格+`\b`（会中途把光标清到
        // 行首 ✗），reflow 正好读到一个**画到一半的光标** → 光标错位 → 叠字/错行
        // （第 131 轮用 BshTermTrace 实证 ✓：`REFLOW 56->53 ... atCol=0` 就是光标被重画
        // 清到 0 列了 ✗）
        //
        // 所以 debounce：暂停一小段时间没有再缩放，才真正 reflow + 发 RESIZE ✓
        // 这样 mksh 的重画在两次 reflow 之间能完整跑完 ✓ 光标永远是可信的 ✓
        // （`syncSizeToView()` 里会再查一次"还没到点"，挡住 onDraw 每帧的兜底同步 ✓）
        resizeHoldUntil = SystemClock.elapsedRealtime() + RESIZE_DEBOUNCE_MS
        removeCallbacks(resizeSync)
        postDelayed(resizeSync, RESIZE_DEBOUNCE_MS)
        invalidate()
    }

    // -----------------------------------------------------------------------
    // 尺寸
    // -----------------------------------------------------------------------

    private fun allocate(newCols: Int, newRows: Int) {
        // ★ 列数变了 → **重排**，不是截断 ✗（第 125 轮，用户要"像 Termux"✓）
        //
        // 原来只在下面"按原列号拷贝"✗ —— 列数一缩，右边那一截直接扔掉 ✗
        // （用户截图：缩小后满屏半截行 ✓）。全屏程序（altScreen）除外：它自己
        // 会按新尺寸重画 ✓ 我们插手反而添乱 ✗
        if (newCols != cols && altScreen == null) {
            reflow(newCols, newRows)
            return
        }
        // 注意：这个函数在**构造函数里**就会被调用一次，那时 `screen` 还是空的，
        // 而 `rows`/`cols` 已经是默认值了。所以拷贝时必须以 `screen` 的**实际**
        // 尺寸为准，不能直接拿 rows 去索引它——否则一启动就数组越界。
        val source = screen
        val sourceRows = source.size
        val sourceCols = if (sourceRows > 0) source[0].size else 0

        val oldRows = rows
        val oldCols = cols
        cols = newCols.coerceAtLeast(2)
        rows = newRows.coerceAtLeast(2)

        val fresh = Array(rows) { Array(cols) { Cell() } }
        val copyRows = min(oldRows, sourceRows)

        // **光标要跟着内容走。**
        //
        // 视图变矮（键盘弹出）时如果只是把光标「夹」进新范围，它会落到一行
        // 和远端解释器完全无关的内容上：远端下一个提示符写在它自己认为的
        // 位置，本地光标却停在旧文字中间——一输入就盖掉那些字（实测症状：
        // 收起键盘再唤出，光标跑到上面的文字里）。
        //
        // 做法和真终端（xterm）一致：只在**光标会被挤出屏幕**时，把它上方
        // 超出的若干行推进回滚历史、内容整体上移、光标跟着上移同样的行数。
        // 光标本来就看得见时**一行都不移**——弹一下键盘不该搅乱屏幕内容。
        val drop = if (rows < copyRows) (cursorY - (rows - 1)).coerceIn(0, copyRows) else 0
        if (drop > 0 && altScreen == null) {
            // 顶部被挤走的行进历史，用户还能翻回去看。
            for (y in 0 until drop) {
                if (source[y].any { it.cp != ' '.code }) scrollback.addLast(source[y])
            }
            while (scrollback.size > MAX_SCROLLBACK) scrollback.removeFirst()
        }

        // 内容按行号保留（顶部对齐），必要时整体上移 `drop` 行。
        for (y in 0 until min(copyRows - drop, rows)) {
            val limit = min(min(cols, oldCols), sourceCols)
            for (x in 0 until limit) {
                fresh[y][x].copyFrom(source[y + drop][x])
            }
        }
        // 变矮时被挤到屏幕外的行也不该丢，推进回滚历史。
        // **但整行空白的不能推**：键盘一弹出，屏幕从 30 行缩到 8 行，
        // 被挤走的那 22 行大部分是新露出来还没写过的空位。把它们推进历史，
        // 用户翻历史时就会看到一大片「中间没有字」的空白，
        // 而且每弹一次键盘就多攒一批。
        if (rows < copyRows && altScreen == null) {
            for (y in max(rows + drop, drop) until copyRows) {
                if (source[y].any { it.cp != ' '.code }) scrollback.addLast(source[y])
            }
            while (scrollback.size > MAX_SCROLLBACK) scrollback.removeFirst()
        }

        screen = fresh
        blankLine = Array(cols) { Cell() }
        // 折行标记跟着内容一起搬（`drop` 要一起算 ✓ 否则重排时逻辑行会拼错 ✗）
        val newWrapped = BooleanArray(rows)
        for (y in 0 until min(copyRows - drop, rows)) {
            newWrapped[y] = wrappedRow.getOrElse(y + drop) { false }
        }
        wrappedRow = newWrapped

        cursorX = cursorX.coerceIn(0, cols - 1)
        // 已经上移过 `drop` 行，这里只做兜底夹取。
        cursorY = (cursorY - drop).coerceIn(0, rows - 1)
        // 行列都变了，旧的"延迟换行"位置不再成立 ✓
        pendingWrap = false

        // 滚动区（DECSTBM）。
        //
        // **如果原来是「整屏」，就必须跟着变成新的整屏**，不能按位移平移：
        // 初始是 0..23，尺寸一变平移到 6..29，`scrollTop` 就不再是 0，
        // `scrollUp` 里「整屏滚动才进回滚历史」的判定永远为假——
        // 结果是回滚历史一条都存不进去，滑动翻历史完全没反应。
        if (scrollTop == 0 && scrollBottom == oldRows - 1) {
            scrollTop = 0
            scrollBottom = rows - 1
        } else {
            scrollTop = scrollTop.coerceIn(0, rows - 1)
            scrollBottom = scrollBottom.coerceIn(scrollTop, rows - 1)
        }
    }

    /**
     * 列数变化时的重排 —— **只重排光标上方** ✓，光标那一逻辑行及以下**一格都不碰** ✓
     * （第 128 轮 ✓ 用户 2026-10-05："要彻底修复这种问题"✓）
     *
     * ## 为什么上一版（整屏重排）会叠字 ✗
     *
     * 第 125 轮那版把**整屏**重新折行 ✓ → **行号布局变了** ✗；
     * 而远端 mksh 重画提示符只会 `\r`（回到**本行**行首）+ 提示符 ✓
     * —— 它只知道"光标在第几行第几列" ✓。两边一差：
     *   * 提示符盖在旧字残留上写 ✗ → 截图里的 `BluetoohShell` ✓
     *   * 打字的重画被掺进去 ✗ → `-stty`（凭空多个 `-` ✓）
     *   * 正好被覆盖的输出就"看不见"了 ✗ → 那行空白 ✓
     * **所以那不是三个 bug，是一个** ✓
     *
     * ## 现在的原则：**远端还在维护的行，本地一个字都不改** ✓
     *
     * * `safeTop` = 光标所在**逻辑行**的首行 ✓（顺着 [wrappedRow] 往上找 ✓）
     * * 行号 ≥ safeTop 的行：**按行号原样搬** ✓（行号守恒 ✓ 列只补齐/裁掉 ✓）
     * * 只把 `0 until safeTop` 这些**已经是历史**的行按新宽度重排 ✓
     *   （重排结果**底部对齐**到 `safeTop-1` ✓ 装不下的顶部行进回滚历史 ✓）
     * * **光标一个数都不改** ✓ —— 这正是远端期待的状态 ✓
     *
     * 于是远端的 `\r` 重画落在**它自己留下的那一行**上 ✓ 想叠字都没有素材 ✓
     * （`reflow()` 是第 125 轮那版整屏重排 ✓ 保留作参考 ✗ 已不再调用 ✓）
     */
    private fun reflowAboveCursor(newCols: Int, newRows: Int) {
        val oldCols = cols
        val oldRows = rows
        if (oldCols < 2 || oldRows < 2 || screen.size < oldRows) return
        val src = screen
        val srcWrapped = wrappedRow

        // 光标那个逻辑行的首行：它和它以下都归远端管 ✓
        var safeTop = cursorY.coerceIn(0, oldRows - 1)
        while (safeTop > 0 && srcWrapped.getOrElse(safeTop - 1) { false }) safeTop--

        // ① 只把光标上方拼成逻辑行（非续行的行尾空格不算内容 ✓）
        val lines = ArrayList<ArrayList<Cell>>()
        var cur = ArrayList<Cell>()
        for (y in 0 until safeTop) {
            val cont = srcWrapped.getOrElse(y) { false }
            var end = min(oldCols, src[y].size)
            if (!cont) while (end > 0 && src[y][end - 1].cp == ' '.code) end--
            for (x in 0 until end) {
                val c = Cell()
                c.copyFrom(src[y][x])
                cur.add(c)
            }
            if (!cont) {
                lines.add(cur)
                cur = ArrayList()
            }
        }
        if (cur.isNotEmpty()) lines.add(cur)

        // ② 新网格
        cols = newCols.coerceAtLeast(2)
        rows = newRows.coerceAtLeast(2)
        val fresh = Array(rows) { Array(cols) { Cell() } }
        val freshWrapped = BooleanArray(rows)

        // ③ 光标那一行及以下：**按行号原样搬** ✓（列多了补空、少了裁掉 ✓ 行号不动 ✓）
        var r = safeTop
        while (r < oldRows && r < rows) {
            var x = 0
            val w = min(min(oldCols, src[r].size), cols)
            while (x < w) {
                fresh[r][x].copyFrom(src[r][x])
                x++
            }
            freshWrapped[r] = srcWrapped.getOrElse(r) { false }
            r++
        }

        // ④ 光标上方按新宽度重铺（逻辑行内换行 = 折行 ✓ 逻辑行之间换行 = 真换行 ✓）
        val laid = ArrayList<Array<Cell>>()
        val laidWrap = ArrayList<Boolean>()
        var line = Array(cols) { Cell() }
        var lx = 0
        for (li in lines.indices) {
            for (cell in lines[li]) {
                if (lx >= cols) {
                    laid.add(line)
                    laidWrap.add(true)
                    line = Array(cols) { Cell() }
                    lx = 0
                }
                line[lx].copyFrom(cell)
                lx++
            }
            laid.add(line)
            laidWrap.add(false)
            line = Array(cols) { Cell() }
            lx = 0
        }
        while (laid.isNotEmpty() && laid.last().all { it.cp == ' '.code }) {
            laid.removeAt(laid.size - 1)
            laidWrap.removeAt(laidWrap.size - 1)
        }

        // ⑤ 底部对齐到 safeTop-1 ✓ 装不下的顶部行进回滚历史 ✓（光标行号因此不变 ✓）
        var from = 0
        if (laid.size > safeTop) {
            val extra = laid.size - safeTop
            for (k in 0 until extra) {
                if (laid[k].any { it.cp != ' '.code }) scrollback.addLast(laid[k])
            }
            while (scrollback.size > MAX_SCROLLBACK) scrollback.removeFirst()
            from = extra
        }
        val put = min(laid.size - from, safeTop)
        val base = safeTop - put
        for (k in 0 until put) {
            val dst = fresh[base + k]
            val s = laid[from + k]
            for (x in 0 until cols) {
                if (x < s.size) dst[x].copyFrom(s[x])
            }
            freshWrapped[base + k] = laidWrap[from + k]
        }

        // ⑥ 宽度**变大**时，光标那一逻辑行的"续行尾巴"要清掉 ✗（第 130 轮，用户截图）
        //
        // 症状：一直放大缩小之后，提示符被折成两行 ✗ 而且断在莫名其妙的地方 ✓
        //   ```
        //   :/storage/emulated/0/Download/Bluet
        //   hShell $                    ← ★ 用户圈的就是这一行
        //   ```
        // 原因：那一行是**当年窄宽度下**折出来的 ✓（`wrappedRow` 记着 ✓）；
        // 变宽之后它本来一行就放得下 ✓，可光标那一行按 §32 的规矩**不准重排** ✗，
        // 旧尾巴就留在下一行 ✓ —— 远端重画提示符只会覆盖**它自己写的那一行** ✗，
        // 从不擦下一行 ✓（mksh 只发 `\r` + 提示符 ✓ 顶多 `ESC[K` 擦到本行尾 ✓）
        //
        // 所以这里把"光标行的续行"清掉 ✓：
        //   * 只动**续行**（`wrappedRow` 连着为真的那几行 ✓）—— 与远端无关 ✓
        //   * 只在**变宽**时做 ✓（变窄时那几行还要用来放续行内容 ✗ 不能清 ✓）
        if (cols > oldCols) {
            var tail = cursorY + 1
            while (tail < rows && freshWrapped.getOrElse(tail - 1) { false }) {
                for (x in 0 until cols) fresh[tail][x] = Cell()
                freshWrapped[tail] = false
                tail++
            }
        }

        screen = fresh
        wrappedRow = freshWrapped
        blankLine = Array(cols) { Cell() }

        // ⑥ 光标：**一个数都不改** ✓ 只把越界的夹回来 ✓
        cursorX = cursorX.coerceIn(0, cols - 1)
        cursorY = cursorY.coerceIn(0, rows - 1)
        pendingWrap = false
        scrollTop = 0
        scrollBottom = rows - 1
    }

    /**
     * 列数变化时把屏幕内容**按逻辑行重新折行** ✓（第 125 轮，用户要"像 Termux"✓）
     *
     * 不这么做的话，[allocate] 只能"按原列号拷贝"✗ → 列一缩，右边那一截直接没了 ✗
     * （用户截图：缩放后整屏半截行 ✓ 而常见终端会重排 ✓）
     *
     * 三步：
     *  1. **拼回逻辑行**：靠 [wrappedRow] 判断"这行是被挤下去的续行"✓，
     *     非续行的**行尾空格不算内容** ✓（否则每行都会带一屁股空格 ✓ 重排后全乱 ✗）
     *  2. **换算光标**：先算它属于第几个逻辑行、行内第几列 ✓
     *  3. **按新宽度重铺**：铺不下就折行 ✓ 铺满屏幕后**整体上移**，
     *     挤出去的行进回滚历史 ✓（和 [allocate] 里"变矮"的处理一致 ✓）
     *
     * ⚠️ 只重排**当前屏幕**：回滚历史里的旧行不动 ✗（那是另一件事 ✓
     * 用户要的是"缩放后眼前这屏别半截" ✓ 先解决这个 ✓）
     */
    private fun reflow(newCols: Int, newRows: Int) {
        val oldCols = cols
        val oldRows = rows
        if (oldCols < 2 || oldRows < 2 || screen.size < oldRows) return

        // ① 拼逻辑行
        val lines = ArrayList<ArrayList<Cell>>()
        var cur = ArrayList<Cell>()
        for (y in 0 until oldRows) {
            val cont = wrappedRow.getOrElse(y) { false }
            val rowWidth = screen[y].size
            var end = min(oldCols, rowWidth)
            if (!cont) while (end > 0 && screen[y][end - 1].cp == ' '.code) end--
            for (x in 0 until end) {
                val c = Cell()
                c.copyFrom(screen[y][x])
                cur.add(c)
            }
            if (!cont) {
                lines.add(cur)
                cur = ArrayList()
            }
        }
        if (cur.isNotEmpty()) lines.add(cur)

        // ② 光标在哪个逻辑行、行内第几列
        val cy = cursorY.coerceIn(0, oldRows - 1)
        var atLine = 0
        var atCol = 0
        for (y in 0 until cy) {
            if (wrappedRow.getOrElse(y) { false }) atCol += oldCols else { atLine++; atCol = 0 }
        }
        atCol += cursorX

        // ③ 铺到新网格
        cols = newCols.coerceAtLeast(2)
        rows = newRows.coerceAtLeast(2)
        screen = Array(rows) { Array(cols) { Cell() } }
        wrappedRow = BooleanArray(rows)
        blankLine = Array(cols) { Cell() }

        var y = 0
        var x = 0
        var cursorLine = -1
        var cursorCol = 0
        for (li in lines.indices) {
            val line = lines[li]
            if (li == atLine) {
                cursorLine = y
                cursorCol = atCol
            }
            for (cell in line) {
                if (x >= cols) {
                    wrappedRow[y] = true
                    y++
                    x = 0
                }
                if (y >= rows) break
                screen[y][x].copyFrom(cell)
                x++
            }
            y++
            x = 0
            if (y >= rows) break
        }
        if (cursorLine < 0) {
            cursorLine = max(0, y - 1)
            cursorCol = 0
        }

        // ④ 光标落位；跑到屏幕外就把内容整体上移，挤出去的进历史
        var targetY = cursorLine + cursorCol / cols
        val targetX = cursorCol % cols
        val shift = (targetY - (rows - 1)).coerceAtLeast(0)
        if (shift > 0) {
            val move = shift.coerceAtMost(rows)
            for (r in 0 until move) {
                if (screen[r].any { it.cp != ' '.code }) scrollback.addLast(screen[r])
            }
            while (scrollback.size > MAX_SCROLLBACK) scrollback.removeFirst()
            for (r in 0 until rows - move) {
                for (c in 0 until cols) screen[r][c].copyFrom(screen[r + move][c])
            }
            for (r in rows - move until rows) {
                for (c in 0 until cols) screen[r][c] = Cell()
            }
            for (r in 0 until rows) {
                wrappedRow[r] = wrappedRow.getOrElse(r + move) { false }
            }
            targetY -= move
        }
        cursorY = targetY.coerceIn(0, rows - 1)
        cursorX = targetX.coerceIn(0, cols - 1)
        pendingWrap = false
        // 重排之后滚动区就是整屏（原来那个 DECSTBM 是按旧行数算的 ✗）
        scrollTop = 0
        scrollBottom = rows - 1
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        // 尺子交给 measureCell()：字号（缩放）也要用它，两处必须同一套算法。
        measureCell()
        syncSizeToView()
        invalidate()
    }

    /**
     * 让行列数跟上视图的**实际像素尺寸**。
     *
     * 只在 `onSizeChanged` 里做是不够的：键盘收起、分屏、折叠屏展开这些情况下，
     * 布局变了但回调的时序未必如预期，结果就是终端只占视图顶部一小块——
     * 行列数停在「键盘还弹着」时的值（实测遇到过：视图已经 1000px 高，
     * `stty size` 却报 8 行）。
     *
     * 所以 `onDraw` 每帧也核对一次，作为兜底。多算几次的代价只是两次除法。
     */
    private fun syncSizeToView() {
        if (width <= 0 || height <= 0) return
        if (cellWidth <= 1f || cellHeight <= 1f) return
        // ★ 缩放 debounce 里先不动 ✓（onDraw 每帧也会调这里，必须一起挡住 ✗）
        // 否则 debounce 被 onDraw 一帧就绕过去了，等于没做 ✓
        if (SystemClock.elapsedRealtime() < resizeHoldUntil) return
        val newCols = max(2, (width / cellWidth).toInt())
        val newRows = max(2, (height / cellHeight).toInt())
        if (newCols != cols || newRows != rows) {
            allocate(newCols, newRows)
            onResize?.invoke(cols, rows)
        }
    }

    /** 当前屏幕尺寸，给 Activity 发 RESIZE 用。 */
    fun terminalCols(): Int = cols
    fun terminalRows(): Int = rows

    /**
     * 视图是不是**已经真的有尺寸**了。
     *
     * 刚 `AndroidView(factory=)` 出来、还没走过 `onSizeChanged` 时，`cols`/`rows`
     * 还是构造时的默认 80x24 —— 拿这个值去建 PTY，远端就会按 80 列折行，
     * 本地按 56 列画，行首全部错位（实测：屏幕上留下半截旧字）。
     * 所以「要不要用这个尺寸去建会话」必须先问这一句。
     */
    fun hasRealSize(): Boolean = width > 0 && height > 0

    // -----------------------------------------------------------------------
    // 输出：把服务端发来的字节喂进来
    // -----------------------------------------------------------------------

    /**
     * 丢掉「上一段输出没写完」的残留状态。
     *
     * 解析器的 ANSI 状态（[state]）和没凑齐的 UTF-8 字节（[pendingBytes]）都是
     * **跨 feed 调用保留**的——正常连续输出时这是必须的，一个转义序列、一个
     * 汉字都可能被切在两块之间。
     *
     * 但**会话边界上必须清掉**：
     *  - 上一段要是停在一个没结束的转义序列中间，我们紧接着写进去的字会被
     *    当成它的参数**吃掉**（实测「吞字」就是这么来的）；
     *  - 残留的半截 UTF-8 会和下一段的开头拼成乱码。
     *
     * 主线程调用（和 [feed] 同一条线程）。
     */
    fun dropPendingInput() {
        state = Parser.GROUND
        pendingBytes = ByteArray(0)
    }

    /** 送一批字节给解析器；线程安全由调用方保证（都在主线程）。 */
    fun feed(data: ByteArray) {
        traceFeed(data)
        // 注意：这里**不**把 scrollOffset 清 0。
        // 用户正翻着历史看的时候，随便来一行提示符重绘就把人拽回底部，
        // 会让人「看不到命令的具体内容」。贴着底部时 scrollOffset 本来就是 0，
        // 新输出照常往下滚；翻着历史时则保持不动（Termux 也是这个行为）。

        // 上一批剩下的、不完整的 UTF-8 序列要接回来。终端输出是按块到达的，
        // 一个汉字 / emoji 完全可能被切在两块中间——直接丢弃的话，
        // 屏幕上就会时不时少字（甚至少一整段）。
        val buf = if (pendingBytes.isEmpty()) data else pendingBytes + data
        pendingBytes = ByteArray(0)

        var i = 0
        while (i < buf.size) {
            val need = utf8Length(buf[i])
            if (i + need > buf.size) {
                // 序列还没收全，留到下一批再解。
                pendingBytes = buf.copyOfRange(i, buf.size)
                break
            }
            val cp = decodeUtf8(buf, i)
            i += need
            if (cp < 0) continue
            handleCodePoint(cp)
        }
        invalidate()
    }

    private fun utf8Length(b: Byte): Int = when {
        b.toInt() and 0x80 == 0 -> 1
        b.toInt() and 0xE0 == 0xC0 -> 2
        b.toInt() and 0xF0 == 0xE0 -> 3
        b.toInt() and 0xF8 == 0xF0 -> 4
        else -> 1
    }

    private fun decodeUtf8(data: ByteArray, at: Int): Int {
        val b0 = data[at].toInt() and 0xFF
        if (b0 < 0x80) return b0
        val len = utf8Length(data[at])
        if (len == 1 || at + len > data.size) return -1
        var cp = b0 and (0xFF shr (len + 1))
        for (k in 1 until len) {
            val b = data[at + k].toInt() and 0xFF
            if (b and 0xC0 != 0x80) return -1
            cp = (cp shl 6) or (b and 0x3F)
        }
        return cp
    }

    private fun handleCodePoint(cp: Int) {
        when (state) {
            Parser.GROUND -> when {
                cp == 0x1B -> {
                    state = Parser.ESC
                }
                cp == 0x0A || cp == 0x0B || cp == 0x0C -> lineFeed()
                cp == 0x0D -> {
                    cursorX = 0
                    pendingWrap = false
                }
                cp == 0x08 -> {
                    if (cursorX > 0) cursorX--
                    pendingWrap = false
                }
                cp == 0x09 -> {
                    cursorX = min(cols - 1, (cursorX / 8 + 1) * 8)
                    pendingWrap = false
                }
                cp == 0x07 -> Unit // 响铃：静音
                cp < 0x20 -> Unit
                else -> putChar(cp)
            }
            Parser.ESC -> when (cp.toChar()) {
                '[' -> {
                    startSequence()
                    state = Parser.CSI
                }
                ']' -> state = Parser.OSC
                'P' -> state = Parser.OSC // DCS：当成 OSC 一样丢掉载荷
                '7' -> {
                    savedX = cursorX; savedY = cursorY; state = Parser.GROUND
                }
                '8' -> {
                    cursorX = savedX; cursorY = savedY; pendingWrap = false; state = Parser.GROUND
                }
                'D' -> {
                    lineFeed(); state = Parser.GROUND
                }
                'M' -> {
                    reverseIndex(); state = Parser.GROUND
                }
                'E' -> {
                    cursorX = 0; lineFeed(); state = Parser.GROUND
                }
                'c' -> {
                    resetScreen(); state = Parser.GROUND
                }
                else -> state = Parser.GROUND
            }
            Parser.CSI -> {
                val c = cp.toChar()
                when {
                    c in '0'..'9' -> {
                        current = current * 10 + (cp - '0'.code)
                        hasCurrent = true
                    }
                    c == ';' -> pushParam()
                    c == '?' || c == '>' || c == '<' || c == '=' -> privateMarker = c
                    c in '@'..'~' -> {
                        pushParam()
                        executeCsi(c)
                        state = Parser.GROUND
                    }
                    else -> intermediate = c // 中间字节，忽略
                }
            }
            Parser.OSC -> {
                // OSC 以 BEL 或 ST(ESC \) 结束，中间是标题之类的载荷，直接丢掉。
                if (cp == 0x07) {
                    state = Parser.GROUND
                } else if (cp == 0x1B) {
                    state = Parser.OSC_ESC
                }
            }
            Parser.OSC_ESC -> {
                state = if (cp == '\\'.code) Parser.GROUND else Parser.OSC
            }
        }
    }

    private fun startSequence() {
        paramCount = 0
        current = 0
        hasCurrent = false
        privateMarker = ' '
        intermediate = ' '
    }

    private fun pushParam() {
        if (paramCount < params.size) {
            params[paramCount++] = if (hasCurrent) current else 0
        }
        current = 0
        hasCurrent = false
    }

    private fun param(index: Int, fallback: Int): Int {
        if (index >= paramCount) return fallback
        val v = params[index]
        return if (v == 0) fallback else v
    }

    // -----------------------------------------------------------------------
    // CSI 执行
    // -----------------------------------------------------------------------

    private fun executeCsi(final: Char) {
        val traceBefore = "$cursorX,$cursorY"
        // 会动光标（或重排屏幕内容）的终结符 → 清掉"延迟换行"标记 ✓
        // SGR(`m`)、模式(`h`/`l`) 不动光标，**不能清** ✗（真终端也不清）
        if (final in "ABCDEFGHfdJKLM@PXs u") pendingWrap = false
        when (final) {
            'A' -> cursorY = max(0, cursorY - param(0, 1))
            'B' -> cursorY = min(rows - 1, cursorY + param(0, 1))
            'C' -> cursorX = min(cols - 1, cursorX + param(0, 1))
            'D' -> cursorX = max(0, cursorX - param(0, 1))
            'E' -> {
                cursorY = min(rows - 1, cursorY + param(0, 1)); cursorX = 0
            }
            'F' -> {
                cursorY = max(0, cursorY - param(0, 1)); cursorX = 0
            }
            'G' -> cursorX = (param(0, 1) - 1).coerceIn(0, cols - 1)
            'd' -> cursorY = (param(0, 1) - 1).coerceIn(0, rows - 1)
            'H', 'f' -> {
                cursorY = (param(0, 1) - 1).coerceIn(0, rows - 1)
                cursorX = (param(1, 1) - 1).coerceIn(0, cols - 1)
            }
            'J' -> eraseDisplay(param(0, 0))
            'K' -> eraseLine(param(0, 0))
            'L' -> insertLines(param(0, 1))
            'M' -> deleteLines(param(0, 1))
            '@' -> insertChars(param(0, 1))
            'P' -> deleteChars(param(0, 1))
            'X' -> eraseChars(param(0, 1))
            'm' -> selectGraphicRendition()
            'h', 'l' -> handleMode(final == 'h')
            's' -> {
                savedX = cursorX; savedY = cursorY
            }
            'u' -> {
                cursorX = savedX; cursorY = savedY
            }
            'r' -> {
                // DECSTBM：设置滚动区。参数缺省表示整屏，且光标回左上角。
                val top = (param(0, 1) - 1).coerceIn(0, rows - 1)
                val bottom = (param(1, rows) - 1).coerceIn(0, rows - 1)
                if (top < bottom) {
                    scrollTop = top
                    scrollBottom = bottom
                    cursorX = 0
                    cursorY = scrollTop
                }
            }
            'n' -> Unit // 设备状态查询
            't' -> Unit // 窗口操作
            else -> Unit
        }
        traceCsi(final, traceBefore)
    }

    /**
     * 诊断：把收到的原始字节按"转义可见"的形式堆进缓冲，攒够一行就打 logcat。
     *
     * `ESC` → `\e`、CR → `\r`、LF → `\n`、高位字节 → `.`（UTF-8 的汉字按字节数变成点，
     * 看控制序列时反而更清楚）。
     */
    private fun traceFeed(data: ByteArray) {
        if (!TRACE || traceBytes >= TRACE_BYTE_LIMIT || traceLines >= TRACE_LINE_LIMIT) return
        for (b in data) {
            val v = b.toInt() and 0xFF
            when {
                v == 0x1B -> traceBuf.append("\\e")
                v == 0x0D -> traceBuf.append("\\r")
                v == 0x0A -> traceBuf.append("\\n")
                v == 0x07 -> traceBuf.append("\\a")
                v == 0x08 -> traceBuf.append("\\b")
                v == 0x09 -> traceBuf.append("\\t")
                v in 0x20..0x7E -> traceBuf.append(v.toChar())
                else -> traceBuf.append('.')
            }
            traceBytes++
        }
        if (traceBuf.length >= 160) flushTrace()
        // 每收够一段就把屏幕前几行记一次：这样"哪一串字节把屏幕搞成这样"能对上 ✓
        if (traceBytes - traceLastDump >= 400) {
            traceLastDump = traceBytes
            flushTrace()
            traceScreen()
        }
    }

    private fun flushTrace() {
        if (traceBuf.isEmpty()) return
        traceLines++
        Log.i(TRACE_TAG, "b=$traceBytes cur=$cursorX,$cursorY ${cols}x${rows} | $traceBuf")
        traceBuf.setLength(0)
    }

    private fun traceCsi(final: Char, before: String) {
        if (!TRACE || traceLines >= TRACE_LINE_LIMIT) return
        flushTrace()
        traceLines++
        Log.i(TRACE_TAG, "CSI $final from=$before -> $cursorX,$cursorY ${cols}x${rows}")
    }

    /** 诊断：屏幕前 12 行的内容（宽字符与不可见字符一律画成 `.`）。 */
    private fun traceScreen() {
        if (!TRACE || traceLines >= TRACE_LINE_LIMIT) return
        Log.i(TRACE_TAG, "--- screen @b=$traceBytes cur=$cursorX,$cursorY")
        for (y in 0 until min(rows, 12)) {
            val sb = StringBuilder()
            for (x in 0 until min(cols, 60)) {
                val cp = screen[y][x].cp
                sb.append(if (cp in 0x21..0x7E) cp.toChar() else if (cp == ' '.code) '_' else '.')
            }
            traceLines++
            Log.i(TRACE_TAG, "row$y|$sb|")
        }
    }

    private fun handleMode(set: Boolean) {
        if (privateMarker != '?') return
        for (i in 0 until paramCount) {
            when (params[i]) {
                25 -> cursorVisible = set
                // 备用屏幕：1049 会顺带保存/恢复光标，47 和 1047 只管屏幕。
                1049 -> if (set) enterAltScreen() else leaveAltScreen()
                1047 -> if (set) enterAltScreen() else leaveAltScreen()
                47 -> if (set) enterAltScreen() else leaveAltScreen()
                // 鼠标上报：1000 只报按下/抬起，1002 加拖拽，1003 再加移动。
                1000, 1002, 1003 -> {
                    mouseMode = if (set) params[i] else 0
                    onMouseModeChanged?.invoke(mouseMode)
                }
                // SGR 扩展坐标编码：能表示任意大的坐标，也不会和 UTF-8 撞车。
                1006 -> mouseSgr = set
                // 括号粘贴：粘贴内容用 ESC[200~ / ESC[201~ 包起来。
                2004 -> bracketedPaste = set
                else -> Unit
            }
        }
    }

    private fun eraseDisplay(mode: Int) {
        when (mode) {
            0 -> {
                eraseLine(0)
                for (y in cursorY + 1 until rows) clearLine(y)
            }
            1 -> {
                eraseLine(1)
                for (y in 0 until cursorY) clearLine(y)
            }
            2, 3 -> for (y in 0 until rows) clearLine(y)
        }
    }

    private fun eraseLine(mode: Int) {
        val line = screen[cursorY]
        when (mode) {
            0 -> for (x in cursorX until cols) line[x].reset()
            1 -> for (x in 0..min(cursorX, cols - 1)) line[x].reset()
            2 -> clearLine(cursorY)
        }
    }

    private fun clearLine(y: Int) {
        val line = screen[y]
        for (x in 0 until cols) line[x].reset()
    }

    private fun eraseChars(n: Int) {
        val line = screen[cursorY]
        for (x in cursorX until min(cols, cursorX + n)) line[x].reset()
    }

    private fun insertChars(n: Int) {
        val line = screen[cursorY]
        for (x in cols - 1 downTo cursorX + n) line[x].copyFrom(line[x - n])
        for (x in cursorX until min(cols, cursorX + n)) line[x].reset()
    }

    private fun deleteChars(n: Int) {
        val line = screen[cursorY]
        for (x in cursorX until cols - n) line[x].copyFrom(line[x + n])
        for (x in max(cursorX, cols - n) until cols) line[x].reset()
    }

    private fun insertLines(n: Int) {
        for (y in rows - 1 downTo cursorY + n) {
            copyLine(y, y - n)
        }
        for (y in cursorY until min(rows, cursorY + n)) clearLine(y)
    }

    private fun deleteLines(n: Int) {
        for (y in cursorY until rows - n) {
            copyLine(y, y + n)
        }
        for (y in max(cursorY, rows - n) until rows) clearLine(y)
    }

    private fun copyLine(dst: Int, src: Int) {
        val from = screen[src]
        val to = screen[dst]
        for (x in 0 until cols) to[x].copyFrom(from[x])
    }

    // -----------------------------------------------------------------------
    // SGR：颜色与属性
    // -----------------------------------------------------------------------

    private fun selectGraphicRendition() {
        if (paramCount == 0) {
            pen.reset()
            return
        }
        var i = 0
        while (i < paramCount) {
            when (val p = params[i]) {
                0 -> pen.reset()
                1 -> pen.bold = true
                4 -> pen.underline = true
                7 -> pen.reverse = true
                22 -> pen.bold = false
                24 -> pen.underline = false
                27 -> pen.reverse = false
                39 -> pen.fg = DEFAULT_FG
                49 -> pen.bg = DEFAULT_BG
                in 30..37 -> pen.fg = ANSI[p - 30]
                in 90..97 -> pen.fg = ANSI[p - 90 + 8]
                in 40..47 -> pen.bg = ANSI[p - 40]
                in 100..107 -> pen.bg = ANSI[p - 100 + 8]
                38, 48 -> {
                    // 扩展颜色：38;5;N（256 色）或 38;2;R;G;B（真彩）
                    val target = if (p == 38) 0 else 1
                    val mode = if (i + 1 < paramCount) params[i + 1] else 0
                    if (mode == 5 && i + 2 < paramCount) {
                        val color = color256(params[i + 2])
                        if (target == 0) pen.fg = color else pen.bg = color
                        i += 2
                    } else if (mode == 2 && i + 4 < paramCount) {
                        val color = Color.rgb(
                            params[i + 2].coerceIn(0, 255),
                            params[i + 3].coerceIn(0, 255),
                            params[i + 4].coerceIn(0, 255),
                        )
                        if (target == 0) pen.fg = color else pen.bg = color
                        i += 4
                    }
                }
                else -> Unit
            }
            i++
        }
    }

    private fun color256(n: Int): Int = when {
        n < 8 -> ANSI[n]
        n < 16 -> ANSI[n]
        n < 232 -> {
            // 6×6×6 色立方
            val c = n - 16
            val r = (c / 36) % 6
            val g = (c / 6) % 6
            val b = c % 6
            Color.rgb(r * 51, g * 51, b * 51)
        }
        else -> {
            val v = 8 + (n - 232) * 10
            Color.rgb(v, v, v)
        }
    }

    // -----------------------------------------------------------------------
    // 写入与滚动
    // -----------------------------------------------------------------------

    private fun putChar(cp: Int) {
        val width = charWidth(cp)
        // 组合用记号（声调符号之类）不占位置，附着在前一个字符上。
        // 我们的格子模型没有「一个格子多个码点」的表示，直接忽略比乱占格好。
        if (width == 0) return

        // **延迟换行**（真终端里的 `do_wrap`）：
        // 在最后一格写完字之后，光标**留在最后一格**并记一个"下一格要换行"的标记 ✓
        // 下一个可打印字符才真的换行；`\r` / `\b` / 光标移动会把标记清掉 ✓
        //
        // 少了这一条，退格就会**多退一格**（光标停在 `cols` 而不是 `cols-1`）✗
        // 而 mksh 行编辑器整行重画全靠 `\r` + `\b` —— 每次重画都错位一格，
        // 屏幕上就是一堆"半截、重复"的字 ✓（第 64 轮实测：输入一行长命令，
        // 数字被重画成三行碎片 ✓）这正是用户说的"输入时会转行，不是正常终端" ✓
        if (pendingWrap) {
            cursorX = 0
            // 被宽度挤下去的 → 这行是"续行"✗（重排时靠它拼回逻辑行 ✓）
            if (cursorY in wrappedRow.indices) wrappedRow[cursorY] = true
            lineFeed()
        }

        // 自动换行：这一格放不下整个宽字符就折行。
        if (cursorX + width > cols) {
            cursorX = 0
            if (cursorY in wrappedRow.indices) wrappedRow[cursorY] = true
            lineFeed()
        }
        val cell = screen[cursorY][cursorX]
        cell.cp = cp
        cell.fg = pen.fg
        cell.bg = pen.bg
        cell.bold = pen.bold
        cell.underline = pen.underline
        cell.reverse = pen.reverse
        cell.cont = false

        // 宽字符占两格：右边那格标记成占位，绘制时跳过。
        if (width == 2 && cursorX + 1 < cols) {
            val next = screen[cursorY][cursorX + 1]
            next.reset()
            next.cont = true
        }
        cursorX += width
        // 写到（或越过）最后一格 → 停在最后一格上，换行留给下一个字符 ✓
        if (cursorX >= cols) {
            cursorX = cols - 1
            pendingWrap = true
        }
    }

    /**
     * 一个码点占几格（East Asian Width）。
     *
     * 终端世界里「宽度」是硬约定：中文、日文、韩文、全角标点、大部分 emoji
     * 都占两格，组合记号不占格。这个函数必须和服务端程序（shell、vim、
     * readline）的判断一致，否则光标就会错位、重绘互相覆盖。
     *
     * 用的是 Unicode 的主要区段，覆盖日常会遇到的字符；没有引入完整的
     * EastAsianWidth 表（那要几千行）。
     */
    private fun charWidth(cp: Int): Int = when {
        cp < 0x20 || cp == 0x7F -> 0
        // 组合用记号：零宽
        cp in 0x0300..0x036F || cp in 0x0483..0x0489 ||
            cp in 0x0591..0x05BD || cp in 0x0610..0x061A ||
            cp in 0x064B..0x065F || cp in 0x0E31..0x0E3A ||
            cp in 0x1AB0..0x1AFF || cp in 0x20D0..0x20FF ||
            cp in 0xFE20..0xFE2F -> 0
        // 东亚宽字符：占两格
        cp in 0x1100..0x115F -> 2   // 谚文字母
        cp in 0x2E80..0x303E -> 2   // 部首、康熙字典、CJK 符号
        cp in 0x3041..0x33FF -> 2   // 平假名、片假名、注音、谚文兼容、CJK 兼容
        cp in 0x3400..0x4DBF -> 2   // CJK 扩展 A
        cp in 0x4E00..0x9FFF -> 2   // CJK 基本区
        cp in 0xA000..0xA4CF -> 2   // 彝文
        cp in 0xAC00..0xD7A3 -> 2   // 谚文音节
        cp in 0xF900..0xFAFF -> 2   // CJK 兼容表意文字
        cp in 0xFE10..0xFE19 -> 2
        cp in 0xFE30..0xFE6F -> 2
        cp in 0xFF00..0xFF60 -> 2   // 全角形式
        cp in 0xFFE0..0xFFE6 -> 2   // 全角符号
        cp in 0x1F300..0x1F64F -> 2 // emoji
        cp in 0x1F900..0x1F9FF -> 2
        cp in 0x20000..0x3FFFD -> 2 // CJK 扩展 B 及以后
        else -> 1
    }

    private fun lineFeed() {
        // 走到下一行 = 光标真的动了 → 延迟换行标记作废 ✓
        pendingWrap = false
        if (cursorY == scrollBottom) {
            scrollUp()
        } else if (cursorY == rows - 1) {
            // 光标卡在屏幕最后一行、但不在滚动区里：不动（这符合 xterm 的行为）
            scrollUp()
        } else {
            cursorY++
        }
        // 落到新行 = 新逻辑行的开头 ✓（[reflow] 靠这一条把逻辑行切开 ✓）
        if (cursorY in wrappedRow.indices) wrappedRow[cursorY] = false
    }

    private fun reverseIndex() {
        pendingWrap = false
        if (cursorY == scrollTop) {
            scrollDown()
        } else if (cursorY == 0) {
            scrollDown()
        } else {
            cursorY--
        }
    }

    /** 在滚动区里上滚一行。 */
    private fun scrollUp() {
        val top = scrollTop.coerceIn(0, rows - 1)
        val bottom = scrollBottom.coerceIn(top, rows - 1)
        // 只有「整屏滚动」才进回滚历史；备用屏幕上更是绝不能进
        // （不然退出 vim 之后历史里全是它画的界面）。
        if (top == 0 && bottom == rows - 1 && altScreen == null) {
            scrollback.addLast(screen[top])
            if (scrollback.size > MAX_SCROLLBACK) scrollback.removeFirst()
        }
        for (y in top until bottom) {
            screen[y] = screen[y + 1]
        }
        screen[bottom] = Array(cols) { Cell() }
        // 折行标记**必须跟着内容一起滚** ✗（不滚的话 [reflow] 会把逻辑行拼错 ✓）
        if (wrappedRow.size == rows) {
            for (y in top until bottom) wrappedRow[y] = wrappedRow[y + 1]
            wrappedRow[bottom] = false
        }
    }

    /** 在滚动区里下滚一行。 */
    private fun scrollDown() {
        val top = scrollTop.coerceIn(0, rows - 1)
        val bottom = scrollBottom.coerceIn(top, rows - 1)
        for (y in bottom downTo top + 1) {
            screen[y] = screen[y - 1]
        }
        screen[top] = Array(cols) { Cell() }
        if (wrappedRow.size == rows) {
            for (y in bottom downTo top + 1) wrappedRow[y] = wrappedRow[y - 1]
            wrappedRow[top] = false
        }
    }

    /** 切到备用屏幕（`vim` / `less` / `top` 进来的时候）。 */
    private fun enterAltScreen() {
        if (altScreen != null) return
        mainScreen = screen
        mainCursorX = cursorX
        mainCursorY = cursorY
        screen = Array(rows) { Array(cols) { Cell() } }
        scrollTop = 0
        scrollBottom = rows - 1
        cursorX = 0
        cursorY = 0
        altScreen = screen
        // **必须把翻页位置清零**：全屏程序要的是整屏画面。
        // 留在历史位置的话，屏幕上半截还是主屏幕的旧输出，
        // 看起来就像「切换备用屏幕失败」。
        scrollOffset = 0
    }

    /** 回到主屏幕（全屏程序退出的时候）。 */
    private fun leaveAltScreen() {
        val saved = mainScreen ?: return
        altScreen = null
        mainScreen = null
        screen = saved
        // **必须按当前尺寸重排一遍**：备用屏幕期间窗口很可能变过大小
        // （键盘弹出/收起就会）。老尺寸的主屏幕直接换回去，`screen` 的行数
        // 就和 `rows` 对不上了，下一帧 onDraw 立刻数组越界。
        allocate(cols, rows)
        cursorX = mainCursorX.coerceIn(0, cols - 1)
        cursorY = mainCursorY.coerceIn(0, rows - 1)
        scrollTop = 0
        scrollBottom = rows - 1
    }

    private fun resetScreen() {
        altScreen = null
        mainScreen = null
        for (y in 0 until rows) clearLine(y)
        cursorX = 0
        cursorY = 0
        pendingWrap = false
        scrollTop = 0
        scrollBottom = rows - 1
        pen.reset()
        scrollback.clear()
    }

    /** 清屏（界面上的「清屏」按钮用）。 */
    fun clear() {
        resetScreen()
        // 新会话不该继承上一个会话的鼠标 / 括号粘贴状态：
        // 连接断开时远端根本没机会发关闭序列。
        resetInputModes()
        invalidate()
    }

    // -----------------------------------------------------------------------
    // 绘制
    // -----------------------------------------------------------------------

    private var cursorVisible = true

    /** 触摸状态：区分「滑动翻历史」和「轻点唤起键盘」。 */
    private var touchDownY = 0f
    private var touchLastY = 0f
    private var touchMoved = false

    /** 当前这次触摸是不是「拖动着调整选区」。 */
    private var selecting = false
    private val touchSlop = android.view.ViewConfiguration.get(context).scaledTouchSlop

    /** 长按手势：选中文字（不是粘贴——终端最需要的是能把输出/路径复制出来）。 */
    private val longPressDetector = android.view.GestureDetector(
        context,
        object : android.view.GestureDetector.SimpleOnGestureListener() {
            override fun onLongPress(e: MotionEvent) {
                // 手指已经滑动过了 = 用户在翻页，不是想选字。
                // 少了这道判断，划得慢一点就会突然弹出选区 + 上下文操作栏，
                // 屏幕高度一变、内容被挤，看起来就像「漏字」。
                if (touchMoved) return
                selectWordAt(
                    (e.y / cellHeight).toInt().coerceIn(0, rows - 1),
                    (e.x / cellWidth).toInt().coerceIn(0, cols - 1),
                )
                draggingHandle = 2 // 长按选中一个词后，直接就能接着拖末尾手柄
            }
        },
    )

    /**
     * 让输入法的「粘贴」菜单项也走我们的路径。
     *
     * 输入法的粘贴最终会落到 `InputConnection.commitText`，那边已经处理了
     * （多字符提交 → 按粘贴对待）。这里额外接管外接键盘的 Ctrl+Shift+V，
     * 那是 Termux 的约定；单独的 Ctrl+V 仍然是终端的 0x16。
     */
    private fun isPasteShortcut(event: KeyEvent): Boolean =
        event.isCtrlPressed &&
            event.isShiftPressed &&
            event.keyCode == KeyEvent.KEYCODE_V

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        // 每帧核对尺寸：键盘收起之类「布局变了但回调没按预期触发」的情况
        // 靠这里兜底，否则终端会一直挤在视图顶部一小块。
        syncSizeToView()
        val scroll = scrollOffset
        for (row in 0 until rows) {
            val y = baseline + row * cellHeight
            val line = lineFor(row, scroll)
            // 这一行在「流」里的绝对行号，选区判定要用它。
            val streamLine = scrollback.size - scroll + row
            var x = 0
            while (x < cols) {
                // 选中的格子统一用高亮底色，所以要并进底色分段里一起算。
                val bg = if (isSelected(streamLine, x)) SELECTION else effectiveBg(line[x])
                var end = x + 1
                while (end < cols) {
                    val next = if (isSelected(streamLine, end)) SELECTION else effectiveBg(line[end])
                    if (next != bg) break
                    end++
                }
                if (bg != DEFAULT_BG) {
                    bgPaint.color = bg
                    canvas.drawRect(
                        x * cellWidth,
                        row * cellHeight,
                        end * cellWidth,
                        (row + 1) * cellHeight,
                        bgPaint,
                    )
                }
                x = end
            }
            for (col in 0 until cols) {
                val cell = line[col]
                // 宽字符的右半边是占位格，不画（左边那格的字形本来就跨两格宽）。
                if (cell.cont || cell.cp == ' '.code) continue
                paint.color =
                    if (isSelected(streamLine, col)) SELECTION_FG else effectiveFg(cell)
                paint.isFakeBoldText = cell.bold
                paint.isUnderlineText = cell.underline
                canvas.drawText(String(Character.toChars(cell.cp)), col * cellWidth, y, paint)
            }
        }
        paint.isFakeBoldText = false
        paint.isUnderlineText = false
        // 选区手柄：用系统的 Material 文本选择图形（Termux 同款），
        // 两端各一个，拖它调整选中范围。
        buildHandles()?.let { (startHandle, endHandle) ->
            startHandle.draw(canvas)
            endHandle.draw(canvas)
        }

        updateDebugDescription()

        // 光标：只在贴着底部、且没有滚动查看历史时画。
        if (cursorVisible && isFocused && cursorOn && scroll == 0) {
            // 延迟换行时 `cursorX` 就停在最后一格上（见 [pendingWrap]），
            // 这里再夹一次只是兜底，防止别的路径把光标算出界 ✓
            val cx = cursorX.coerceIn(0, cols - 1)
            val cy = cursorY.coerceIn(0, rows - 1)
            bgPaint.color = CURSOR
            canvas.drawRect(
                cx * cellWidth,
                cy * cellHeight,
                (cx + 1) * cellWidth,
                (cy + 1) * cellHeight,
                bgPaint,
            )
            val cell = screen.getOrNull(cy)?.getOrNull(cx)
            if (cell != null && !cell.cont && cell.cp != ' '.code) {
                paint.color = DEFAULT_BG
                canvas.drawText(
                    String(Character.toChars(cell.cp)),
                    cx * cellWidth,
                    baseline + cy * cellHeight,
                    paint,
                )
            }
        }
    }

    private fun lineFor(row: Int, scroll: Int): Array<Cell> {
        // 把「回滚历史 + 当前屏幕」当成**一条连续的流**，视图在上面开一个窗口，
        // 窗口底部距离流末尾 `scroll` 行。以前是「只画回滚历史，超出部分填空白」，
        // 于是往下看一点点的时候屏幕下半截全是空白；`ping` 这种持续输出会让
        // 回滚区不停变长，那条空白的边界就跟着上下飘——「中间时不时没字」。
        return fitRow(lineAt(scrollback.size - scroll + row) ?: blankLine)
    }

    /** 补行用的草稿（复用，别在 `onDraw` 里每帧 new ✗）。 */
    private var scratchRow = Array(0) { Cell() }

    /**
     * 把一行补齐成**当前 `cols` 宽** ✓（第 125 轮修：放大到极限会闪退 ✗）
     *
     * 崩溃原文：
     * ```
     * java.lang.ArrayIndexOutOfBoundsException: length=39; index=39
     *   at com.bshell.sender.TerminalView.onDraw(TerminalView.kt:1691)
     * ```
     * 根因：`onDraw` 一直假设"每行都是 `cols` 格"✗，而**回滚历史里存的是
     * 当年那个宽度下写的行** ✓（缩放会改宽度 ✗ 重排也往历史里推行 ✓）
     * → 行只有 39 格、循环却按 40 列走 → 越界 ✓
     *
     * 修在一处：进 `onDraw` 之前把行对齐 ✓ 短了补空格 ✓ 长了（老行更宽）
     * 就只取前 `cols` 格 ✓ —— 画出来和真终端一致（历史按当前宽度裁 ✓）
     */
    private fun fitRow(src: Array<Cell>): Array<Cell> {
        if (src.size == cols) return src
        if (scratchRow.size != cols) scratchRow = Array(cols) { Cell() }
        for (x in 0 until cols) {
            if (x < src.size) scratchRow[x].copyFrom(src[x]) else scratchRow[x] = Cell()
        }
        return scratchRow
    }

    private fun effectiveFg(cell: Cell): Int = if (cell.reverse) cell.bg else cell.fg
    private fun effectiveBg(cell: Cell): Int = if (cell.reverse) cell.fg else cell.bg

    // -----------------------------------------------------------------------
    // 输入：键盘与触摸
    // -----------------------------------------------------------------------

    /**
     * 直接接管输入法，**不做行缓冲**。
     *
     * 终端里按一个键就该立刻送到远端（`vim`、`top` 都靠这个），
     * 而不是像 EditText 那样攒成一行再回车。
     */
    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_NULL
        outAttrs.imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_FULLSCREEN
        return object : BaseInputConnection(this, false) {
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                if (text == null) return true
                val s = text.toString()
                // 粘滞 CTRL 优先：点了 CTRL 再按屏幕键盘上的 C，就该发 0x03。
                if (applyStickyModifiers(s)) return true
                // 一次提交多个字符，基本只可能是粘贴（输入法剪贴板、长按粘贴、
                // 系统自动填充）。开着括号粘贴时要把这一整段包起来，
                // 而逐字输入的单个字符不能包——否则远端会把每个字母都当成一次粘贴。
                if (s.length > 1) pasteText(s) else send(s.toByteArray(Charsets.UTF_8))
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_DOWN) handleKey(event)
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                // 软键盘的退格
                repeat(beforeLength) { send(byteArrayOf(0x7F)) }
                return true
            }
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (handleKey(event)) return true
        return super.onKeyDown(keyCode, event)
    }

    /** 把一个按键翻译成终端该收到的字节。返回 true 表示已处理。 */
    private fun handleKey(event: KeyEvent): Boolean {
        // Ctrl+Shift+V = 粘贴（外接键盘）。单独的 Ctrl+V 留给终端当 0x16。
        if (isPasteShortcut(event)) {
            pasteFromClipboard()
            return true
        }
        val ctrl = event.isCtrlPressed
        when (event.keyCode) {
            KeyEvent.KEYCODE_ENTER -> {
                send(byteArrayOf(0x0D)); return true
            }
            KeyEvent.KEYCODE_DEL -> {
                send(byteArrayOf(0x7F)); return true
            }
            KeyEvent.KEYCODE_TAB -> {
                send(byteArrayOf(0x09)); return true
            }
            KeyEvent.KEYCODE_ESCAPE -> {
                send(byteArrayOf(0x1B)); return true
            }
            KeyEvent.KEYCODE_DPAD_UP -> {
                send(seq("[A")); return true
            }
            KeyEvent.KEYCODE_DPAD_DOWN -> {
                send(seq("[B")); return true
            }
            KeyEvent.KEYCODE_DPAD_RIGHT -> {
                send(seq("[C")); return true
            }
            KeyEvent.KEYCODE_DPAD_LEFT -> {
                send(seq("[D")); return true
            }
            KeyEvent.KEYCODE_MOVE_HOME -> {
                send(seq("[H")); return true
            }
            KeyEvent.KEYCODE_MOVE_END -> {
                send(seq("[F")); return true
            }
            KeyEvent.KEYCODE_PAGE_UP -> {
                scrollBy(rows / 2); return true
            }
            KeyEvent.KEYCODE_PAGE_DOWN -> {
                scrollBy(-rows / 2); return true
            }
        }
        // Ctrl+字母 -> 控制字符（Ctrl+C = 0x03，终端会把它变成 SIGINT）
        if (ctrl) {
            val ch = event.unicodeChar
            if (ch in 'a'.code..'z'.code) {
                send(byteArrayOf((ch - 'a'.code + 1).toByte()))
                return true
            }
            if (ch in 'A'.code..'Z'.code) {
                send(byteArrayOf((ch - 'A'.code + 1).toByte()))
                return true
            }
            return false
        }

        // 可打印字符：**必须在这里自己处理**。
        //
        // 软键盘走的是 InputConnection.commitText，但硬件键盘和 `adb shell input
        // text` 是以「KeyEvent + unicodeChar」的形式送过来的。自定义 View 不处理
        // 就没人处理了，字符会被静默丢掉——终端看起来完全没反应。
        val unicode = event.unicodeChar
        if (unicode != 0 && !event.isAltPressed) {
            val s = String(Character.toChars(unicode))
            // 屏幕键盘 / 外接键盘都可能走这里，粘滞 CTRL 一样要生效。
            if (applyStickyModifiers(s)) return true
            send(s.toByteArray(Charsets.UTF_8))
            return true
        }
        return false
    }

    private fun seq(body: String) = ("\u001b$body").toByteArray(Charsets.US_ASCII)

    private fun send(bytes: ByteArray) {
        if (bytes.isEmpty()) return
        // 用户一敲键就回到最新内容。翻着历史打字的话，自己敲的东西
        // 和远端的回应都看不见，会让人以为「按键没生效」。
        if (scrollOffset != 0) {
            scrollOffset = 0
            invalidate()
        }
        onInput?.invoke(bytes)
    }

    /** 供按键行调用：送一段原始字节。 */
    fun sendBytes(bytes: ByteArray) = send(bytes)

    /** 供按键行调用：送一个字符串（UTF-8）。 */
    fun sendText(text: String) = send(text.toByteArray(Charsets.UTF_8))

    /**
     * 粘贴一段文本。
     *
     * 远端开了括号粘贴（`?2004`）就加 `ESC[200~` / `ESC[201~` 包起来。
     *
     * 这里**不做任何字符替换**：换行原样发（终端里粘贴多行本来就该是多行），
     * 远端 shell 靠括号粘贴的标记来判断这些换行是不是「用户按了回车」。
     */
    fun pasteText(text: String) {
        if (text.isEmpty()) return
        val payload = text.toByteArray(Charsets.UTF_8)
        if (bracketedPaste) {
            send(PREFIX_PASTE)
            send(payload)
            send(SUFFIX_PASTE)
        } else {
            send(payload)
        }
    }

    /** 从系统剪贴板粘贴。 */
    fun pasteFromClipboard() {
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE)
            as? android.content.ClipboardManager ?: return
        val text = clipboard.primaryClip
            ?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)
            ?.coerceToText(context)
            ?.toString()
        if (text.isNullOrEmpty()) return
        pasteText(text)
    }

    /** 远端是否开着括号粘贴（界面可以据此提示）。 */
    fun isBracketedPaste(): Boolean = bracketedPaste

    /** 鼠标上报模式变化时通知界面更新按钮。 */
    var onMouseModeChanged: ((Int) -> Unit)? = null

    /** 现在是不是在把触摸当鼠标发给远端。 */
    fun isMouseReporting(): Boolean = mouseMode != 0

    /**
     * 强制关掉鼠标上报。
     *
     * 鼠标模式是**远端程序**打开的，正常退出时它会自己关。但如果那个程序
     * 崩了、或者关闭序列在路上丢了，模式就会一直开着——这时用户点屏幕
     * 只会发出鼠标事件，**连输入法都拉不起来**，等于把终端卡死了。
     * 必须给用户一条出路。
     */
    fun disableMouseReporting() {
        if (mouseMode == 0) return
        mouseMode = 0
        onMouseModeChanged?.invoke(0)
        invalidate()
    }

    /**
     * 清掉远端设置过的输入模式。
     *
     * 每次新连接都调一次：上一个会话留下的鼠标模式 / 括号粘贴不该带到
     * 新会话里来（连接断了的时候远端根本没机会关闭它们）。
     */
    fun resetInputModes() {
        mouseMode = 0
        mouseSgr = false
        bracketedPaste = false
        onMouseModeChanged?.invoke(0)
    }

    /**
     * 粘滞 CTRL。
     *
     * 点一下功能键行的 CTRL 变亮，接着敲的那个字母就变成控制字符
     * （Ctrl+C = 0x03，终端会把它变成 SIGINT 打断前台程序）。
     *
     * **软键盘也要走这条路**：输入法是通过 `commitText` 把字符交进来的，
     * 和功能键行完全不是一条路；只在按键行里判断的话，
     * 用户点了 CTRL 再按屏幕键盘上的 C 就什么都不会发生。
     */
    var ctrlArmed = false
        set(value) {
            field = value
            onCtrlChanged?.invoke(value)
        }

    /** CTRL 状态变化时通知界面更新按钮文字。 */
    var onCtrlChanged: ((Boolean) -> Unit)? = null

    /**
     * 粘滞 ALT。
     *
     * 终端里 `Alt+x` 等价于「`ESC` 前缀 + `x`」，读行编辑（bash/readline）
     * 靠它做「按词跳转」之类。Termux 的功能键行里也有这一颗。
     */
    var altArmed = false
        set(value) {
            field = value
            onAltChanged?.invoke(value)
        }

    /** ALT 状态变化时通知界面更新按钮文字。 */
    var onAltChanged: ((Boolean) -> Unit)? = null

    /**
     * 把粘滞的 CTRL / ALT 应用到这次输入上。
     * 返回 true 表示已经处理完，调用方不要再发原字符。
     */
    private fun applyStickyModifiers(text: String): Boolean {
        if (text.length != 1) return false
        if (!ctrlArmed && !altArmed) return false
        val upper = text[0].uppercaseChar()
        var body: ByteArray = text.toByteArray(Charsets.UTF_8)

        if (ctrlArmed) {
            val code = ctrlCodeFor(upper) ?: return false
            body = byteArrayOf(code.toByte())
            ctrlArmed = false
        }
        if (altArmed) {
            body = byteArrayOf(0x1B) + body
            altArmed = false
        }
        send(body)
        return true
    }

    /** 字母和几个符号对应的控制字符。 */
    private fun ctrlCodeFor(upper: Char): Int? = when {
        upper in 'A'..'Z' -> upper.code - 'A'.code + 1
        upper == '@' -> 0
        upper == '[' -> 27
        upper == '\\' -> 28
        upper == ']' -> 29
        upper == '^' -> 30
        upper == '_' -> 31
        else -> null
    }

    /**
     * 如果 CTRL 正待用、而这次输入正好是单个字母/符号，就把它变成控制字符发走。
     * 返回 true 表示已经处理完，调用方不要再发原字符。
     */
    private fun scrollBy(delta: Int) {
        // 备用屏幕（vim / less / top 这类全屏程序）没有「回滚历史」可言：
        // 那个屏幕是程序自己画的一整幅画面。让本地翻页生效的话，
        // 屏幕上半截会显示主屏幕的历史、下半截显示程序画面，看着就像
        // 「备用屏幕坏了」。
        if (altScreen != null) return
        scrollOffset = (scrollOffset + delta).coerceIn(0, scrollback.size)
        invalidate()
    }

    /**
     * 把内部状态挂到 `contentDescription` 上。
     *
     * `uiautomator dump` 能看到它，排查「备用屏幕是不是进了」「视图是不是
     * 被翻到历史里去了」这类问题时，比截图猜要可靠得多。
     */
    private fun updateDebugDescription() {
        // 选区状态也放进来：拖手柄这类问题靠截图猜不出来，
        // 得能看到「到底有没有判定成在拖手柄」「锚点焦点各在哪」。
        val sel = if (selectionActive) {
            "a${selAnchorCol}@${selAnchorLine}-f${selFocusCol}@${selFocusLine}"
        } else {
            "none"
        }
        val (hs, he) = buildHandles()?.let { it.first.bounds to it.second.bounds }
            ?: (null to null)
        contentDescription = "alt=" + (altScreen != null) +
            " scroll=" + scrollOffset +
            " sb=" + scrollback.size +
            " cur=" + cursorX + "," + cursorY +
            " size=" + cols + "x" + rows +
            " mouse=" + mouseMode +
            " bp=" + bracketedPaste +
            " sel=" + sel +
            " drag=" + draggingHandle +
            " h1=" + (hs?.let { "${it.left},${it.top}-${it.right},${it.bottom}" } ?: "-") +
            " h2=" + (he?.let { "${it.left},${it.top}-${it.right},${it.bottom}" } ?: "-") +
            " cell=" + cellWidth.toInt() + "x" + cellHeight.toInt()
    }

    /**
     * 触摸。
     *
     * 两种模式：
     *
     * * 远端**没**开鼠标上报 —— 手指上下滑就是翻本地回滚历史，
     *   轻点一下唤起键盘。这是看历史输出时最顺手的方式。
     * * 远端**开了**鼠标上报（`vim set mouse=a`、`tmux`、`htop`）——
     *   触摸变成鼠标事件发给远端，本地滚动让位。终端就是这么约定的，
     *   不然全屏程序里的点击、选择都没法用。
     */
    override fun onTouchEvent(event: MotionEvent): Boolean {
        // **多指 = 缩放，而且必须在最前面拦掉。**
        //
        // 两条理由，都是踩过才知道的：
        //   1. 多指事件一旦漏进下面的单指状态机，就会被当成「拖动翻历史」
        //      或「长按选字」——捏合过程中凭空冒出选区手柄，缩放完全没法用；
        //   2. 外壳是 Compose 的 HorizontalPager，横向捏合会被它抢成翻页。
        //      所以要显式把这一串事件从父容器手里要过来（AndroidView 嵌在
        //      可滑动容器里的标准解法）。
        //
        // 这里**不动** longPressDetector 的状态：它没收到 DOWN，自然也不会
        // 判定长按；捏合结束后手指抬起，它会安静地当没发生过。
        if (event.pointerCount > 1) {
            scaling = true
            touchMoved = true // 这一串手势已经不算「轻点」了
            draggingHandle = 0
            parent?.requestDisallowInterceptTouchEvent(true)
            scaleDetector.onTouchEvent(event)
            return true
        }
        if (event.actionMasked == MotionEvent.ACTION_UP ||
            event.actionMasked == MotionEvent.ACTION_CANCEL
        ) {
            // 松手后把拦截权还给外层，否则翻页手势会一直失效
            if (scaling) {
                scaling = false
                parent?.requestDisallowInterceptTouchEvent(false)
            }
        }

        // **先判断这一下有没有按在选区手柄上。**
        //
        // 按在手柄上就整个手势交给拖拽，绝不能再喂给长按检测器——否则手指
        // 压住手柄超过 500ms（抓握的自然动作）长按就会触发，选区被重新选成
        // 一个词、手柄跑到别处，表现就是「手柄怎么拖都不动」。
        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
            draggingHandle = hitTestHandle(event.x, event.y)
            if (draggingHandle != 0) touchMoved = true
        }
        if (draggingHandle == 0) longPressDetector.onTouchEvent(event)

        // 鼠标上报模式下触摸默认当鼠标；但已经有选区时让位给选区操作
        // ——不能复制比鼠标拖动更让人难受。
        if (mouseMode != 0 && !selectionActive) return handleMouseTouch(event)

        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                touchDownY = event.y
                touchLastY = event.y
                if (draggingHandle == 0) touchMoved = false
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                if (draggingHandle != 0) {
                    dragHandleTo(draggingHandle, event.x, event.y)
                    return true
                }
                if (kotlin.math.abs(event.y - touchDownY) > touchSlop) touchMoved = true
                if (touchMoved) {
                    // 手指往下滑 = 往回看更早的输出（scrollOffset 是「离底部多少行」）
                    val rowsMoved = ((event.y - touchLastY) / cellHeight).toInt()
                    if (rowsMoved != 0) {
                        scrollBy(rowsMoved)
                        touchLastY += rowsMoved * cellHeight
                    }
                }
                return true
            }
            MotionEvent.ACTION_UP -> {
                if (draggingHandle != 0) {
                    draggingHandle = 0
                    return true
                }
                if (!touchMoved) {
                    if (selectionActive) {
                        // 轻点别处 = 取消选区
                        clearSelection()
                    } else {
                        requestFocus()
                        showKeyboard()
                    }
                }
                return true
            }
            MotionEvent.ACTION_CANCEL -> {
                draggingHandle = 0
                return true
            }
        }
        return super.onTouchEvent(event)
    }

    /**
     * 这个码点算不算「词的一部分」。
     *
     * 空白和常见的分隔标点都算边界——中文没有空格，不加标点的话
     * 一整行会连成一个词，长按选出来就是一大段。
     *
     * 注意 `/`、`-`、`.`、`_` **不算**边界：`/data/local/tmp`、`bsh-androidd`、
     * `1.20.0` 都是一个整体，从中间断开反而不合理。
     */
    private fun isWordCodePoint(cp: Int): Boolean {
        if (Character.isWhitespace(cp)) return false
        return when (cp) {
            ':'.code, '：'.code,
            ','.code, '，'.code,
            ';'.code, '；'.code,
            '。'.code, '、'.code,
            '（'.code, '）'.code,
            '('.code, ')'.code,
            '【'.code, '】'.code,
            '「'.code, '」'.code,
            '“'.code, '”'.code,
            '！'.code, '？'.code,
            '"'.code, '\''.code,
            -> false
            else -> true
        }
    }

    /** 这个点是不是落在某个选区手柄上（返回 1 或 2，没有则 0）。 */
    private fun hitTestHandle(x: Float, y: Float): Int {
        if (!selectionActive) return 0
        // 命中范围比图形本身放宽一大圈：手柄画得再大也就几十像素，
        // 手指没那么准，宁可放宽也别让人按不住。
        val slop = 18f * resources.displayMetrics.density
        val (start, end) = buildHandles() ?: return 0
        if (start.contains(x, y, slop)) return 1
        if (end.contains(x, y, slop)) return 2
        return 0
    }

    /**
     * 拖手柄：只有被拖的那一端动，另一端钉住。
     *
     * 这就是「调整选中范围」该有的行为——以前是拖哪儿都动焦点端，
     * 想缩小选区就只能从末尾往回拖，起点永远改不了。
     */
    /**
     * 圆头相对于尖端的纵向偏移。
     *
     * 手指压在圆头上，而圆头是**悬在文字行下面**的。直接用手指的 y 算行号
     * 会多算一两行——起点手柄于是被判成「越过了终点」，每一次拖动都被
     * 拒绝，表现就是「左手柄怎么拖都不动」。
     */
    private val handleBulbOffset: Float
        get() = HANDLE_BULB_DP * 1.55f * resources.displayMetrics.density

    private fun dragHandleTo(handle: Int, x: Float, y: Float) {
        // 先把圆头的偏移减掉，把手指位置还原成尖端位置，再算行号。
        val tipY = y - handleBulbOffset
        val row = (tipY / cellHeight).toInt().coerceIn(0, rows - 1)
        val col = (x / cellWidth).toInt().coerceIn(0, cols - 1)
        val line = streamLineOf(row)
        val cells = lineAt(line) ?: return
        val c = col.coerceIn(0, cells.size - 1)
        // **不阻止两端交叉**：拖过头就让两个手柄交换位置，这正是用户期待的
        // 行为（Android 原生选区也是这样）。交叉之后 `selectionRange()`
        // 会把锚点和焦点重新排序，所以选区始终是合法的一段；
        // 手指继续拖动的仍然是同一个逻辑端点，只是它换到了另一头。
        if (handle == 1) {
            selAnchorLine = line
            selAnchorCol = c
        } else {
            selFocusLine = line
            selFocusCol = c
        }
        actionMode?.title = selectionTitle()
        invalidate()
    }

    /** 鼠标上报打开时：把触摸翻译成 xterm 鼠标序列。 */
    private fun handleMouseTouch(event: MotionEvent): Boolean {
        val col = (event.x / cellWidth).toInt().coerceIn(0, cols - 1) + 1
        val row = (event.y / cellHeight).toInt().coerceIn(0, rows - 1) + 1
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                requestFocus()
                sendMouse(0, col, row, press = true)
                return true
            }
            // 只有 1002/1003 才报拖动中的位置，1000 不报。
            MotionEvent.ACTION_MOVE -> {
                if (mouseMode >= 1002) sendMouse(32, col, row, press = true)
                return true
            }
            MotionEvent.ACTION_UP -> {
                sendMouse(0, col, row, press = false)
                return true
            }
            MotionEvent.ACTION_CANCEL -> return true
        }
        return true
    }

    /** 滚轮（外接鼠标、触控板）。 */
    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_SCROLL && mouseMode != 0) {
            val vertical = event.getAxisValue(MotionEvent.AXIS_VSCROLL)
            if (vertical != 0f) {
                val col = (event.x / cellWidth).toInt().coerceIn(0, cols - 1) + 1
                val row = (event.y / cellHeight).toInt().coerceIn(0, rows - 1) + 1
                // 64 = 上滚，65 = 下滚
                sendMouse(if (vertical > 0f) 64 else 65, col, row, press = true)
                return true
            }
        }
        return super.onGenericMotionEvent(event)
    }

    /**
     * 发一个鼠标事件。
     *
     * SGR 编码（`?1006`）是 `CSI < b ; x ; y M`（按下/移动）或 `m`（抬起），
     * 坐标是 1 基、不封顶——现代程序都走这条。
     *
     * 老的 X10 编码是 6 字节 `ESC [ M b x y`，每个值加 32，所以坐标最大只能到
     * 223，而且抬起要单独用 button=3 表示。留着是为了兼容没开 1006 的程序。
     */
    private fun sendMouse(button: Int, col: Int, row: Int, press: Boolean) {
        if (mouseSgr) {
            val final = if (press) 'M' else 'm'
            send("\u001b[<$button;$col;$row$final".toByteArray(Charsets.US_ASCII))
        } else {
            val b = if (press) button else 3
            send(
                byteArrayOf(
                    0x1B, '['.code.toByte(), 'M'.code.toByte(),
                    (32 + b).toByte(),
                    (32 + col.coerceAtMost(223)).toByte(),
                    (32 + row.coerceAtMost(223)).toByte(),
                )
            )
        }
    }

    private fun showKeyboard() {
        val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE)
            as? android.view.inputmethod.InputMethodManager
        imm?.showSoftInput(this, android.view.inputmethod.InputMethodManager.SHOW_IMPLICIT)
    }

    /** 回滚历史有多少行（调试/测试用）。 */
    fun scrollbackLines(): Int = scrollback.size

    /** 当前是否在看历史（0 = 贴着底部）。 */
    fun scrollOffsetLines(): Int = scrollOffset

    /** 光标闪烁。 */
    fun startBlink() {
        cursorOn = true
        postDelayed(blink, 500)
    }

    private val blink = object : Runnable {
        override fun run() {
            cursorOn = !cursorOn
            invalidate()
            postDelayed(this, 500)
        }
    }

    fun updateCursorVisible(visible: Boolean) {
        cursorVisible = visible
    }

    /** VT 解析器的状态机。 */
    private object Parser {
        const val GROUND = 0
        const val ESC = 1
        const val CSI = 2
        const val OSC = 3
        const val OSC_ESC = 4
    }

    companion object {
        /** 回滚历史最多留多少行。 */
        private const val MAX_SCROLLBACK = 2000

        /** 缩放 debounce：暂停这么久没有再缩放，才真正 reflow + 发 RESIZE（毫秒）。 */
        private const val RESIZE_DEBOUNCE_MS = 300L

        /**
         * **诊断开关**：把收到的原始字节、每条 CSI 的落点、屏幕前几行都打到 logcat
         * （tag `BshTermTrace`）。查"提示符开头少字 / 行首半截"这类问题**只能靠它** ——
         * 屏幕上的结果说不清是哪一条控制序列被解释错了 ✓
         *
         * **现在关着**（第 80 轮）：终端那三轮定位（横幅错位、长命令回显花屏、
         * PTY 尺寸对不上）都已经修完并真机验过 ✓ 留着它只会刷 logcat、白耗性能 ✗
         *
         * 再遇到终端画面问题时：把这里改回 `true`，重编，然后
         * `adb logcat -d -s BshTermTrace` 就能拿到原始字节流与每行落点 ✓
         * （有流量上限：30000 字节 / 3000 行，不会把日志刷爆 ✓）
         */
        private const val TRACE = false
        private const val TRACE_TAG = "BshTermTrace"
        private const val TRACE_BYTE_LIMIT = 30000
        private const val TRACE_LINE_LIMIT = 3000

        /**
         * 终端字号的默认值与上下限（像素）。
         *
         * 30f 是**加缩放之前写死的那个值**，所以默认观感与迁移前完全一致；
         * 20–64px 折算约 7–24sp —— 再小看不清，再大一行放不下几个字。
         */
        const val DEFAULT_TEXT_SIZE_PX = 30f
        const val MIN_TEXT_SIZE_PX = 20f
        const val MAX_TEXT_SIZE_PX = 64f

        /** 功能键 `A-` / `A+` 每次调整的步长（像素）。 */
        const val TEXT_SIZE_STEP_PX = 2f

        /** 括号粘贴的起止标记。 */
        private val PREFIX_PASTE = "\u001b[200~".toByteArray(Charsets.US_ASCII)
        private val SUFFIX_PASTE = "\u001b[201~".toByteArray(Charsets.US_ASCII)

        /** 上下文操作栏的菜单项 id。 */
        private const val MENU_COPY = 1
        private const val MENU_PASTE = 2
        private const val MENU_SELECT_ALL = 3

        private const val DEFAULT_FG = 0xFFE0E0E0.toInt()
        private const val DEFAULT_BG = 0xFF101014.toInt()
        private const val CURSOR = 0xFF8AB4F8.toInt()

        /** 选区高亮底色 / 前景色。 */
        private const val SELECTION = 0xFF2F5DA8.toInt()
        private const val SELECTION_FG = 0xFFFFFFFF.toInt()

        /** 选区手柄的颜色（跟着主题色走）。 */
        private const val HANDLE_FILL = 0xFF2F5DA8.toInt()

        /** 手柄圆头的半径（dp）。拖动时要用它换算偏移，所以放在这里共享。 */
        private const val HANDLE_BULB_DP = 8.5f

        /** 标准 16 色，按深色主题配的。 */
        private val ANSI = intArrayOf(
            0xFF1A1A1A.toInt(), // 黑
            0xFFE06C75.toInt(), // 红
            0xFF98C379.toInt(), // 绿
            0xFFE5C07B.toInt(), // 黄
            0xFF61AFEF.toInt(), // 蓝
            0xFFC678DD.toInt(), // 品红
            0xFF56B6C2.toInt(), // 青
            0xFFD0D0D0.toInt(), // 白
            0xFF5C6370.toInt(), // 亮黑
            0xFFFF7B86.toInt(),
            0xFFB6E39A.toInt(),
            0xFFFFD68A.toInt(),
            0xFF7CC4FF.toInt(),
            0xFFDC9BF0.toInt(),
            0xFF6FD3DE.toInt(),
            0xFFFFFFFF.toInt(),
        )
    }
}
