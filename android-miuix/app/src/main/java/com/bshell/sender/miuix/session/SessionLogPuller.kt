package com.bshell.sender.miuix.session

import android.os.Handler
import com.bshell.sender.ShellLink
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.nio.CharBuffer
import java.nio.charset.CharsetDecoder
import java.nio.charset.CodingErrorAction

/**
 * `TerminalSession` 往那条**文件事件流**上挂的唯一接收者。
 *
 * 为什么要有这个接口 ✗：蓝牙那条路上，"谁来接 `FILE_DATA` / `FILE_END` / `FILE_OK`"
 * 原来是写死的 `BluetoothDownload?` ✗（见 `TerminalSession.btDownload`）——
 * 而历史日志回看**也要**用同一条事件流 ✓（协议里传输只有一条通道 ✓）。
 * 抽成接口之后两种消费者（下载器 / 日志拉取器）用同一个槽 ✓ 语义不变 ✓。
 *
 * ⚠️ **同一个时刻只能有一个** ✗（执行端那边 `FileHandler.active` 也是单槽 ✓）——
 * 所以谁要接管事件流，先看 `btDownload?.running` ✓ 见 [SessionCenter] 里的判据 ✓。
 *
 * ⚠️ `onData` / `onEnd` / `onFileOk` **都在读循环线程上** ✗ ——
 * 实现方绝不能在里面碰 Compose 状态 ✗（`BluetoothDownload` 的注释里记着这条 ✓）。
 */
interface BtFileSink {
    /** 正在跑（`TerminalSession.onFileOk` 用它判断这条 FILE_OK 是不是给自己的 ✓）。 */
    val running: Boolean

    fun onData(bytes: ByteArray)

    fun onEnd()

    /** `payload` = `总大小 \t 偏移 \t 路径`（执行端 `begin_read` 先回的那条 ✓）。 */
    fun onFileOk(payload: String)
}

/**
 * **历史日志分段拉取器**（只读 ✓）。
 *
 * 走的完全是**现成的文件通道** ✓ —— 不依赖任何新协议 ✓：
 * ```
 *   ShellLink.requestFileGet(path, offset, CHUNK)
 *     → 执行端 FileOk{size = 文件总大小, offset}   （先回，用来知道"还有多少没拉" ✓）
 *     → FileData × N                              （原始字节 ✓）
 *     → FileEnd                                   （这一段拉完 ✓）
 * ```
 * 一次只拉 [CHUNK] 字节 ✗ —— 不这么限的话一个几百 MB 的日志会一次全推过来 ✓
 * （执行端 `begin_read` 的 `length = 0` 就是"读到文件尾" ✓ 我们**永远不传 0** ✓）。
 *
 * 线程规矩（和 `BluetoothDownload` 完全一样 ✓）：
 * * [onData] 在读循环线程 → **只往缓冲区里塞字节** ✓
 * * 解码 / 回调一律 `main.post` 回主线程 ✓（界面只被主线程碰 ✓）
 */
class SessionLogPuller(
    private val main: Handler,
    private val callback: Callback,
) : BtFileSink {

    /** 回调都在**主线程**上 ✓。 */
    interface Callback {
        /** 文件总大小（执行端报的 ✓；同一次拉取只报一次 ✓）。 */
        fun onLogTotal(total: Long)

        /** 一段原始字节（可能被切成多块 ✓）。 */
        fun onLogChunk(bytes: ByteArray)

        /** 这一段拉完了。`error != null` 表示出错 ✓。 */
        fun onLogDone(error: String?)
    }

    override var running: Boolean = false
        private set

    /**
     * 有没有收到过 `FileOk`（用来区分"文件是空的"和"对端压根没理我" ✓）。
     *
     * `@Volatile`：写它的在读循环线程 ✗ 读它的在主线程 ✓（只用于显示，不影响正确性 ✓）
     */
    @Volatile
    var sawTotal: Boolean = false
        private set

    /** 这一次实际收到多少字节 ✓（同上：跨线程读，只用于显示 ✓）。 */
    @Volatile
    var received: Long = 0L
        private set

    private val lock = Any()
    private val buffer = ByteArrayOutputStream()

    @Volatile
    private var drainScheduled = false

    @Volatile
    private var finished = false

    /**
     * 发起一段拉取。**必须是主线程**（要改 [running] 这些字段 ✓）。
     *
     * @param offset 从文件第几个字节开始（0 = 开头 ✓）
     * @param length 这一段最多拉多少字节（**不能传 0** ✓ 那是"读到文件尾" ✓）
     */
    fun start(link: ShellLink, path: String, offset: Long, length: Long): Boolean {
        if (running) return false
        running = true
        finished = false
        sawTotal = false
        received = 0L
        synchronized(lock) { buffer.reset() }
        val ok = runCatching { link.requestFileGet(path, offset, length) }.getOrDefault(false)
        if (!ok) {
            running = false
            finished = true
            return false
        }
        return true
    }

    /** 取消：对端可能还会发块 ✓ 丢掉即可 ✗ **不关连接** ✓（用户取消的只是这次回看 ✓）。 */
    fun cancel() {
        running = false
        finished = true
        synchronized(lock) { buffer.reset() }
    }

    // ------------------------------------------------------------------
    // 读循环线程
    // ------------------------------------------------------------------

    override fun onData(bytes: ByteArray) {
        if (!running || finished) return
        received += bytes.size
        synchronized(lock) { buffer.write(bytes) }
        scheduleDrain()
    }

    override fun onEnd() {
        if (finished) return
        finished = true
        // 最后一块也要先解出来再收尾 ✗（顺序反了会丢尾巴 ✓）
        scheduleDrain()
        main.post {
            running = false
            callback.onLogDone(null)
        }
    }

    override fun onFileOk(payload: String) {
        if (!running) return
        val size = payload.split("\t").getOrNull(0)?.toLongOrNull() ?: return
        if (sawTotal) return
        sawTotal = true
        main.post { callback.onLogTotal(size) }
    }

    /** 失败路径：`TerminalSession.onFileFailure` 转过来的（主线程 ✓）。 */
    fun fail(message: String) {
        if (finished) return
        finished = true
        running = false
        main.post { callback.onLogDone(message) }
    }

    private fun scheduleDrain() {
        if (drainScheduled) return
        drainScheduled = true
        main.post {
            drainScheduled = false
            val chunk = synchronized(lock) {
                if (buffer.size() == 0) {
                    ByteArray(0)
                } else {
                    val out = buffer.toByteArray()
                    buffer.reset()
                    out
                }
            }
            if (chunk.isNotEmpty()) callback.onLogChunk(chunk)
        }
    }

    companion object {
        /**
         * 一段拉多少字节。
         *
         * 64 KiB 是折中 ✓：太小（4 KiB）在慢链路上要几十个来回才能看完一屏日志 ✗；
         * 太大（1 MiB）会让"打开就看最近"等很久 ✓（蓝牙实测 ~100 KB/s 量级 ✓）。
         */
        const val CHUNK = 64 * 1024L
    }
}

/**
 * 日志字节 → **能读的文本** ✓。
 *
 * 两件事都必须**跨块保持状态** ✗，否则分块拉取会在边界上出洋相 ✓：
 *   1. **UTF-8**：一个汉字被切在两块之间 → 各自解出半个字符 ✗
 *      （`CharsetDecoder` 的 `decode(..., endOfInput = false)` 会把不完整的尾巴留在输入缓冲里 ✓
 *       下一块拼上再解 ✓ —— 这正是它比 `String(bytes, UTF_8)` 强的地方 ✓）
 *   2. **ANSI 转义**：日志里全是 `ESC[0;32m` 这类着色序列 ✗（执行端的 PTY 输出原样落盘 ✓）；
 *      而且它可能**跨块**切成两半 ✗ → 所以转义状态也必须跨块保留 ✓
 *
 * 顺带把 `\r` 全丢掉 ✓ —— PTY 输出里 CR 只用于"回到行首重画" ✓
 * （进度条那种），在只读回看里留着它只会把行首吃掉 ✓。
 */
class LogTextDecoder {

    private val decoder: CharsetDecoder = Charsets.UTF_8.newDecoder()
        .onMalformedInput(CodingErrorAction.REPLACE)
        .onUnmappableCharacter(CodingErrorAction.REPLACE)

    private var pending = ByteArray(0)
    private var state = STATE_TEXT

    /** 喂一段字节，返回**这一刻**能解出来的可读文本（可能是空串 ✓）。 */
    fun decode(bytes: ByteArray): String {
        if (bytes.isEmpty() && pending.isEmpty()) return ""
        val all = if (pending.isEmpty()) bytes else pending + bytes
        val input = ByteBuffer.wrap(all)
        val output = CharBuffer.allocate(all.size + 4)
        runCatching { decoder.decode(input, output, false) }
        output.flip()
        pending = ByteArray(input.remaining()).also { input.get(it) }
        return filter(output)
    }

    /** 把攒着的半个字符丢掉（换文件 / 重新载入时用 ✓）。 */
    fun reset() {
        pending = ByteArray(0)
        state = STATE_TEXT
        runCatching { decoder.reset() }
    }

    private fun filter(chars: CharBuffer): String {
        val sb = StringBuilder(chars.remaining())
        while (chars.hasRemaining()) {
            val c = chars.get()
            when (state) {
                STATE_ESC -> state = when (c) {
                    '[' -> STATE_CSI
                    ']' -> STATE_OSC
                    // 两字节转义（ESC c / ESC ( B …）：吃掉这一个字符就完事 ✓
                    else -> STATE_TEXT
                }
                STATE_CSI -> if (c in '\u0040'..'\u007E') state = STATE_TEXT
                STATE_OSC -> when (c) {
                    '\u0007' -> state = STATE_TEXT          // BEL 收尾 ✓
                    '\u001B' -> state = STATE_OSC_ESC       // 可能是 ST（ESC \）✓
                }
                STATE_OSC_ESC -> state = if (c == '\\') STATE_TEXT else STATE_OSC
                else -> when (c) {
                    '\u001B' -> state = STATE_ESC
                    '\r' -> Unit                             // 丢掉 CR（见类注释 ✓）
                    '\u0008' -> Unit                         // 退格也丢掉 ✓
                    else -> sb.append(c)
                }
            }
        }
        return sb.toString()
    }

    private companion object {
        const val STATE_TEXT = 0
        const val STATE_ESC = 1
        const val STATE_CSI = 2
        const val STATE_OSC = 3
        const val STATE_OSC_ESC = 4
    }
}
