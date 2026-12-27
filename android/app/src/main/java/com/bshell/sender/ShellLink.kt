package com.bshell.sender

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.UUID
import kotlin.concurrent.thread

/**
 * 持有 RFCOMM socket，并在 socket 与 Rust 引擎之间搬运字节。
 *
 * 安卓没有能直接从 Rust 调用的原生 RFCOMM API，所以 socket 放在 Kotlin 这边，
 * 协议逻辑全部在 `libbshell_android.so` 里：
 *
 * ```
 *   input.read(buf)  -> BshNative.nativeFeed(handle, buf)
 *   BshNative.nativePoll(handle)      -> 交给界面的事件
 *   BshNative.nativeTakeOut(handle)   -> output.write(bytes)
 * ```
 *
 * 回调来自读取线程，调用方负责切回 UI 线程。
 *
 * 注意这里**不持有任何面向界面的文案**：断开原因以字符串资源 id 的形式回传，
 * 由 Activity 去取本地化文本，这样这个类里不会漏出硬编码英文。
 */
class ShellLink(
    /**
     * 底下那条字节链路：蓝牙或 WiFi。
     *
     * 会话状态机（握手、重连、出箱、身份切换）只此一份，两条链路共用。
     */
    private val transport: ShellTransport,
    /**
     * 目标设备的**身份**：蓝牙名和蓝牙地址。
     *
     * 就算这次走的是 WiFi，界面也该显示这个而不是 IP——用户认的是「哪台设备」，
     * 不是「哪个地址」。IP 属于链路信息，放到「目标设备信息」那一行去说。
     */
    private val deviceName: String,
    private val deviceAddr: String,
    private val token: String,
    private val requestedMode: Int,
    /**
     * 客户端点名的执行身份：0 普通 / 1 root / 2 Shizuku。
     *
     * 是 `var` 而不是 `val`：用户可以在会话中途改，改完即时下发；
     * 如果当时还没握手完成，就留给下一次握手用。
     */
    @Volatile
    private var requestedElevate: Int,
    /**
     * 终端视图的列数和行数。
     *
     * **握手时就要报给服务端**：它握完手立刻建 PTY，之后再发 RESIZE 就晚了
     * ——PTY 会按默认 80x24 建起来，远端和本地对「一行有多宽」的理解不一致，
     * 长输出的换行位置对不上，屏幕上会留下上一段的半截旧字（实测踩过）。
     */
    private val cols: Int,
    private val rows: Int,
    private val listener: Listener,
) {
    interface Listener {
        /** 握手通过。`mode` 是服务端实际授予的模式，`summary` 是 key=value 字段串。 */
        fun onHandshake(mode: Int, summary: String)

        /** 输出块。`isError` 区分标准错误与标准输出。 */
        fun onOutput(id: Int, bytes: ByteArray, isError: Boolean)

        /** 命令结束。`flags` 是 ExitFlags 位标记。 */
        fun onExit(id: Int, code: Int, flags: Int)

        /** 请求被拒绝或服务端失败。`code` 是协议里的错误码。 */
        fun onFailure(id: Int, code: Int, message: String)

        /** 字节流不可恢复，必须重连。 */
        fun onProtocolError(message: String)

        /** 第 `attempt` 次重连尝试（共 `total` 次）。 */
        fun onRetrying(attempt: Int, total: Int)

        /** 已断开。 */
        fun onDisconnected(result: Disconnect) = Unit
        fun onDisconnected(source: ShellLink, result: Disconnect) = onDisconnected(result)

        /**
         * 对端返回了目录内容。
         *
         * `payload` 是文本：第一行是实际路径，之后每行 `D|F \t 名字 \t 大小 \t 时间`。
         * 用文本而不是二进制，是因为它就在 JNI 边界上，文本在 logcat 里能直接看。
         */
        fun onFileList(payload: String)

        /** 蓝牙下载：收到一块文件数据。 */
        fun onFileData(bytes: ByteArray)

        /** 蓝牙下载：对端发完了。 */
        fun onFileEnd()

        /** 对端报来了自己的网络地址（`"端口\t地址1\t地址2..."`）。 */
        fun onNetInfo(text: String)

        /** 中途切换执行身份成功。`shell` 是服务端现在真正在用的解释器。 */
        fun onElevateOk(elevate: Int, shell: String)

        /** 就地复制/移动的结果：`"大小\t偏移\t最终路径"`。 */
        fun onFileOk(payload: String)

        // -------------------------------------------------------------------
        // 会话保活（协议 v2）
        //
        // ⚠️ **这三个必须给默认实现** ✗ ——
        // 本文件是**共享**的（`android/` 和 `android-miuix/` 两棵树都用它，
        // 后者由构建脚本从 `android/app/src/main/java` 同步过去）。
        // 原版客户端那棵树里的实现类不关心会话保活，没有默认实现的话它会
        // **编译不过**——那是把不在本功能范围内的东西牵连进来。
        //
        // 回调来自读循环线程，调用方自己切回 UI 线程（本项目一贯的规矩）。
        // -------------------------------------------------------------------

        /**
         * 会话元数据：`SESSION_LIST` 的应答，或执行端主动单发的一条。
         *
         * @param count 这条事件带了几行会话；**0 = 一台在线的都没有**
         * @param text 第一行 `boot=<执行端启动标识>`，之后每个会话一行，
         *   制表符分隔的字段见 [ShellEvent.SessionInfo]
         */
        fun onSessionInfo(count: Int, text: String) {}

        /**
         * 会话输出（回放或实时）。
         *
         * @param sessionId 现在附着的那个会话（见 [attachedSessionId]）
         * @param seqStart 这一块的起始序号（64 位序号的低 32 位）
         * @param bytes 原始字节；**为空 = 纯定位标记**（执行端在回放开头发一条，
         *   用来告诉你「我这里从 seqStart 开始给你」，据此判断有没有丢一段）
         */
        fun onSessionReplay(sessionId: String, seqStart: Long, bytes: ByteArray) {}

        /** 会话没了（被杀 / 解释器自己退出）。界面要把自己记的「上次会话」清掉。 */
        fun onSessionGone(sessionId: String) {}
    }

    /**
     * 一次连接的结局。
     *
     * @param reasonRes 断开原因，取 [R.string] 里的 `reason_*` 资源
     * @param detail 底层异常附带的原始信息，可能为 null（属于技术细节，不翻译）
     * @param attempts 这次连接**一共尝试了几次**（1 = 一次成功或没重试过）。
     *   `reasonRes` 是 `reason_connect_failed` 且这个值大于 1 时，界面会说清
     *   「已尝试 N 次」，而不是只丢一句连接失败。
     */
    data class Disconnect(
        val reasonRes: Int,
        val detail: String? = null,
        val attempts: Int = 1,
    )

    companion object {
        /** 蓝牙串口协议（SPP），与服务端默认 UUID 一致。 */
        val DEFAULT_UUID: UUID = UUID.fromString("00001101-0000-1000-8000-00805f9b34fb")

        private const val TAG = "BshLink"
        private const val READ_BUFFER = 8 * 1024
        /** 写入线程等待新请求的最长时间。 */
        private const val WRITER_POLL_MS = 200L

        /** 连接失败时的重试次数。 */
        private const val CONNECT_ATTEMPTS = 3

        /** 每次重试之间等多久（第 n 次等 n × 这个值）。 */
        private const val RETRY_BACKOFF_MS = 1200L
    }

    private var handle: Long = 0L

    @Volatile
    private var closing = false

    @Volatile
    private var output: OutputStream? = null

    /** 待刷出箱的请求。容量 1：多个请求合并成一次 drain。 */
    private val flushRequests = LinkedBlockingQueue<Unit>(1)

    /** 唯一的写入者线程。 */
    private var writer: Thread? = null

    /** 本次连接已经尝试了几次；重试用尽时界面会把它显示出来。 */
    @Volatile
    private var connectAttempts: Int = 0

    /** 握手被接受后为 true。 */
    @Volatile
    var connected: Boolean = false
        private set

    /** 服务端实际授予的会话模式（0 = exec，1 = shell）。 */
    val mode: Int get() = if (handle == 0L) requestedMode else BshNative.nativeMode(handle)

    /**
     * 握手完成了没有。
     *
     * 服务端在握手之前只认 HELLO，别的消息一律拒绝并断开连接——所以切换身份
     * 必须等这个为真。重连之后由新的 HelloOk 重新置位。
     */
    @Volatile
    private var handshaken = false

    /**
     * 握手期间攒下的窗口尺寸，握手成功后立刻补发。
     *
     * 视图的尺寸回调随时会来（重连窗口里键盘一弹就中），而握手前那条
     * `RESIZE` 会被服务端拒掉、整条连接作废——所以先存下来。
     */
    @Volatile
    private var pendingResize: Pair<Int, Int>? = null

    /**
     * 现在附着在哪个会话上（没有就是 null）。
     *
     * **为什么这个字段必须在这里** ✗：`SESSION_REPLAY` 那条事件里**没有会话 id**
     * —— 引擎发出去时 `Event.id` 用的是消息信封的**关联 id**（会话类消息恒为 0），
     * 会话 id 只出现在 `SESSION_INFO` / `SESSION_OK` 的 payload 里。
     * 界面要的 `onSessionReplay(id, ...)` 只能靠这个字段补上。
     *
     * 置位时机：`SESSION_OK` 说 attached=true 时；清掉时机：attached=false、
     * 收到 `SESSION_GONE`、以及**断开连接**（脱附的意思就是"这条通道不再是
     * 那个会话的窗口"，但**会话本身照跑**）。
     */
    @Volatile
    var attachedSessionId: String? = null
        private set

    /**
     * 客户端已经收到的**下一个字节序号**（重连后自动附回时当 `from_seq` 用）。
     *
     * 由执行端对齐后的值更新（`SESSION_OK.next_seq`）；`SESSION_REPLAY`
     * 也能推它，但重连只信 `SESSION_OK`（回放起点是执行端说了算）。
     */
    @Volatile
    var receivedSeq: Long = 0L
        private set

    /**
     * 会话中途换执行身份。
     *
     * 服务端收到之后：exec 模式下一条命令就是新身份；shell / PTY 模式会
     * **重启常驻解释器**（shell 里的 cd、变量会丢，和 `exit` 再 `su` 一样——
     * 身份写在进程上，这是切换的固有代价）。结果通过
     * [Listener.onElevateOk] 回来。
     */
    fun setElevate(elevate: Int) {
        requestedElevate = elevate
        val h = handle
        Log.i(TAG, "BSH_ELEVATE send=$elevate handle=$h handshaken=$handshaken")
        // **只有握手完成了才能发。**
        //
        // 服务端在握手之前只认 HELLO，别的消息一律回「expected HELLO, got ...」
        // 并且断开连接。用户如果正好在自动重连的那一瞬间切换，就会把刚建起来的
        // 连接打掉——踩过这个坑。没连上时只记住选择，交给下一次握手。
        if (h == 0L || !handshaken) return
        BshNative.nativeSetElevate(h, elevate)
        // **必须自己刷出箱。**
        //
        // 引擎只是把消息排进 outbox，真正写 socket 的是读循环里那句
        // flushOut——也就是说只有**收到数据**时才会顺带把待发的东西送出去。
        // 终端安静的时候（刚连上、没输出）这条消息就会一直躺在 outbox 里，
        // 服务端永远收不到。其它发送方法（sendCommand / cancel / ping）都跟着
        // 这一句，这里当时漏了。
        // **不能在这里直接写 socket**：切换身份是用户点下拉框触发的，
        // 也就是在主线程上。TCP 的写会被 StrictMode 判成
        // NetworkOnMainThreadException 直接崩掉（蓝牙 socket 不受这条管，
        // 所以换成 WiFi 终端之后才暴露出来）。交给写入线程去写。
        requestFlush()
    }

    /**
     * 落盘过、还没能写回引擎的附身令牌（见 [sessionImportToken]）。
     *
     * 留着它是为了**顺序无关**：引擎句柄是 [start] 里才建出来的，上层
     * 完全可能先 `sessionImportToken(...)` 再 `start()`；反过来先 start()
     * 再导，那条路 [sessionImportToken] 会当场写进去，这个字段保持为空。
     */
    @Volatile
    private var pendingAttachToken: String? = null

    /** Rust 核心的协议版本。 */
    fun protocolVersion(): Int = runCatching { BshNative.nativeProtocolVersion() }.getOrDefault(0)

    /** 开始连接并开始搬运字节。立即返回，结果看回调。 */
    fun start() {
        handle = BshNative.nativeNew()
        // 把上层先导进来的令牌补写回去（顺序无关，见 pendingAttachToken）。
        // ⚠️ 必须赶在 `nativeHello` 之前，也必须在 `HelloOk` 到达之前：
        // 用户重连后第一件事就是 `sessionAttach`，而它要的就是这个令牌。
        // 等 `HelloOk` 到了也无妨——那时引擎会带上**服务端新给**的令牌，
        // 覆盖掉这个旧值（服务端只在握手时给一次，新值才是对的）。
        pendingAttachToken?.let { token ->
            pendingAttachToken = null
            sessionImportToken(token)
        }
        thread(name = "bsh-link", isDaemon = true) { run(handle) }
    }

    @SuppressLint("MissingPermission")
    private fun run(engine: Long) {
        var reasonRes = R.string.reason_closed_by_user
        var detail: String? = null
        try {
            // 建链交给传输实现：蓝牙要处理配对/服务发现，WiFi 要处理连接超时，
            // 重试策略两边一样（见 ShellTransport.connect）。
            //
            // 重试次数记在这里，断开时界面要显示「试了几次」——传输实现自己
            // 那份只服务于它自己的日志。
            transport.connect { attempt, total ->
                connectAttempts = attempt
                listener.onRetrying(attempt, total)
            }

            val out = transport.output ?: throw IOException("no output stream")
            output = out
            // 写入线程从这里开始接管所有「排完队要送出去」的活儿。
            startWriter()
            val input: InputStream = transport.input ?: throw IOException("no input stream")

            handshaken = false
            BshNative.nativeHello(engine, token, requestedMode, requestedElevate, cols, rows)
            flushOut(engine, out)

            val buffer = ByteArray(READ_BUFFER)
            while (!closing) {
                val read = input.read(buffer)
                if (read < 0) {
                    // 服务端正常关闭
                    reasonRes = R.string.reason_closed_by_peer
                    break
                }
                if (read == 0) continue

                val fed = BshNative.nativeFeed(engine, buffer.copyOf(read))
                // ★ 记下"这一轮到底喂进去多少、引擎收不收"（2026-10-04 查收不到回复）
                // 回复的**字节有没有到客户端**，只有这一行能证明 ✓
                // 有这行却没有 onFileList ⇒ 客户端解析/派发丢了 ✓
                // 连这行都没有 ⇒ 字节压根没到（执行端没写出去 / 链路）✓
                android.util.Log.i("BshBt", "read ${read}B -> feed=$fed")
                if (fed < 0) {
                    reasonRes = R.string.reason_engine_rejected
                    break
                }
                dispatch(engine)
                flushOut(engine, out)

                if (BshNative.nativeFatal(engine) != 0) {
                    reasonRes = R.string.reason_stream_broken
                    // 来自 Rust 协议层的技术细节，保持原文
                    detail = BshNative.nativeFatalMessage(engine).ifBlank { null }
                    break
                }
            }
        } catch (e: SecurityException) {
            reasonRes = R.string.reason_permission
            detail = e.message
        } catch (e: IOException) {
            // 我们主动 close()（比如切换会话模式）时，读取也会抛 IOException。
            // 那不是连接失败，别报成红的「连接失败」吓人。
            if (closing) {
                reasonRes = R.string.reason_closed_by_user
            } else {
                reasonRes = R.string.reason_connect_failed
                detail = e.message
            }
        } catch (e: Throwable) {
            if (closing) {
                reasonRes = R.string.reason_closed_by_user
            } else {
                reasonRes = R.string.reason_unexpected
                detail = e.message
            }
        } finally {
            closing = true
            runCatching { transport.close() }
            output = null
            connected = false
            // 断开 = **脱附**（协议 v2 里"断开"的全部含义）：会话本身照跑。
            // 所以这里只清本地记账，**不发 SESSION_DETACH**——链路已经没了，
            // 发不出去，而且执行端在通道失效时自己会脱掉那条 sink。
            // `receivedSeq` 留着：重连后自动附回要从这里接着要。
            attachedSessionId = null
            if (handle != 0L) {
                BshNative.nativeFree(handle)
                handle = 0L
            }
            listener.onDisconnected(this, Disconnect(reasonRes, detail, connectAttempts))
        }
    }

    private fun dispatch(engine: Long) {
        val blob = BshNative.nativePoll(engine)
        if (blob.isEmpty()) return
        for (event in EventCodec.parse(blob)) {

            when (event) {
                is ShellEvent.HelloOk -> {
                    handshaken = true
                    connected = true
                    // 握手期间攒下的窗口尺寸，现在补发——HELLO 必须是第一条
                    // 消息，尺寸不能抢在它前面（见 sendResize 的说明）。
                    pendingResize?.let { (c, r) ->
                        pendingResize = null
                        sendResize(c, r)
                    }
                    listener.onHandshake(event.mode, event.summary)
                }
                is ShellEvent.Output -> listener.onOutput(event.id, event.bytes, event.isError)
                is ShellEvent.Exit -> listener.onExit(event.id, event.code, event.flags)
                is ShellEvent.Failure -> listener.onFailure(event.id, event.code, event.message)
                is ShellEvent.ProtocolError -> listener.onProtocolError(event.message)
                is ShellEvent.Pong -> Unit
                is ShellEvent.FileList -> listener.onFileList(event.text)
                is ShellEvent.FileData -> listener.onFileData(event.bytes)
                is ShellEvent.FileEnd -> listener.onFileEnd()
                is ShellEvent.NetInfo -> listener.onNetInfo(event.text)
                is ShellEvent.ElevateOk -> listener.onElevateOk(event.elevate, event.shell)
                is ShellEvent.FileOk -> listener.onFileOk(event.text)
                // 会话保活（v2）。三个都直接转发，**一个字都不记日志**：
                // SESSION_INFO / SESSION_REPLAY 里都可能带着终端内容。
                //
                // ⚠️ `SESSION_OK`（附身 / 脱附 / 结束的确认）走的是**同一个**
                // `ShellEvent.SessionInfo`（core 侧两条消息共用一个 kind），
                // 这里不做区分、原样转发；要区分只能看 payload 形状
                // （单行 `id \t next_seq \t attached`）。见 `EventCodec` 的注释。
                is ShellEvent.SessionInfo -> {
                    val fields = ShellEvent.parseSessionInfo(event.text)
                    if (fields.size == 3) {
                        val (id, _, attached) = fields
                        if (attached == "1") attachedSessionId = id
                        if (attached == "0" && attachedSessionId == id) attachedSessionId = null
                    }
                    listener.onSessionInfo(event.count, event.text)
                }
                is ShellEvent.SessionReplay -> {
                    listener.onSessionReplay(attachedSessionId.orEmpty(), event.seqStart, event.bytes)
                }
                is ShellEvent.SessionGone -> {
                    // 会话没了：把自己记的那个清掉，否则下次重连会去附一个
                    // 不存在的会话。
                    if (attachedSessionId == event.id) {
                        attachedSessionId = null
                        receivedSeq = 0L
                    }
                    listener.onSessionGone(event.id)
                }
            }
        }
    }

    @Synchronized
    private fun flushOut(engine: Long, out: OutputStream) {
        val pending = BshNative.nativeTakeOut(engine)
        if (pending.isEmpty()) return
        try {
            out.write(pending)
            out.flush()
        } catch (e: IOException) {
            Log.w(TAG, "write failed", e)
        }
    }

    /**
     * 请求把引擎的出箱写出去。**任何线程都能调，包括主线程** ✓
     *
     * ⚠️ **这里不能自己动手写 socket** ✗ —— 这是第 87 轮那个崩溃的根因 ✓：
     * 文件传输页在主线程上调 `requestFileList()` → 它调本函数 → 本函数**直接**
     * `out.write(...)` ✗ → 对 TCP socket 而言，主线程写网络会被 StrictMode 判成
     * `NetworkOnMainThreadException`，**进程当场崩掉** ✗✗
     * （栈：`flushPending` → `flushOut` → `SocketOutputStream.write` ✓ 有完整 crash log ✓）
     *
     * 为什么以前没暴露 ✗：**蓝牙 socket 不受这条策略管** ✓ 所以走蓝牙列目录/取文件一直好好的 ✓
     * 一换成 WiFi 链路（TCP），第一次点「浏览对端文件」必崩 ✓
     * —— 用户报的"WiFi 取文件只得到 0 字节文件""切回来什么都没了"，有一大半是它 ✓
     *
     * 现在：只**通知写入线程**（`bsh-writer` ✓ 队列容量 1，多余的请求自动合并 ✓），
     * 自己一行都不写 ✓ —— 写 socket 的活儿永远只在后台线程上干 ✓
     */
    fun flushPending(): Boolean {
        if (handle == 0L || output == null) return false
        requestFlush()
        return true
    }

    /**
     * 请求把引擎的出箱写出去。**任何线程都能调，包括主线程。**
     *
     * 为什么不直接写：`sendCommand` / `setElevate` / `sendResize` 这些都是
     * 用户操作触发的，跑在主线程上。写 `java.net.Socket` 会被 StrictMode 判成
     * `NetworkOnMainThreadException` **直接崩掉**——蓝牙 socket 不受这条管，
     * 所以以前一直没暴露；一换成 WiFi 终端，每次连接必崩。
     *
     * 队列容量 1：一个待处理请求就代表「把出箱排空」，本来就会把攒下的全部
     * 拿走，所以多余的请求合并掉正好。
     */
    private fun requestFlush() {
        if (closing) return
        flushRequests.offer(Unit)
    }

    /** 唯一的写入者：收到请求就把出箱排空。 */
    private fun startWriter() {
        if (writer != null) return
        writer = thread(name = "bsh-writer", isDaemon = true) {
            while (!closing) {
                try {
                    flushRequests.poll(WRITER_POLL_MS, TimeUnit.MILLISECONDS)
                } catch (e: InterruptedException) {
                    Thread.currentThread().interrupt()
                    break
                }
                val h = handle
                val out = output ?: continue
                if (h == 0L) continue
                synchronized(this) { flushOut(h, out) }
            }
        }
    }

    /** 引擎发送队列里还压着多少字节（上传循环用它做背压）。 */
    fun outboxLen(): Int {
        val h = handle
        return if (h == 0L) 0 else BshNative.nativeOutLen(h)
    }

    /**
     * 请对端列一个目录（`path` 传空串 = 对端的接收目录）。
     *
     * 结果是**异步**回来的：读循环收到 `FILE_LIST_OK` 会走
     * [Listener.onFileList]。蓝牙只有一条链路，所有往返都只能这样。
     */
    fun requestFileList(path: String): Boolean {
        val h = handle
        if (h == 0L || !connected) return false
        // ⚠️ `nativeFileList` 的返回值**不能吞** ✗（第 81 轮修的就是这里）
        //
        // 它返回非 0 = **根本没排进发送队列**（引擎已关 / 发送队列满 / 链路已经半死）✗
        // 吞掉它，调用方就以为"发出去了"，于是界面**一直等一个永远不会来的回复** ✗
        // —— 这正是"蓝牙列目录偶尔不回、界面一直转圈"最像的成因 ✓
        // 现在如实返回 false，界面立刻显示「蓝牙列目录发不出去（会话可能刚断开）」✓
        val rc = BshNative.nativeFileList(h, path)
        android.util.Log.i("BshBt", "nativeFileList($path) rc=$rc")
        if (rc != 0) return false
        // 请求刚排进引擎的发送队列，得马上推出去——读循环这时可能正阻塞着。
        flushPending()
        // ★ 1 秒后回看发送队列还剩多少字节（2026-10-04 查"TCP 会话链路文件消息不回"）
        // 队列排空了 = **请求确实写出去了** ✓ → 问题在对端（或回包）✓
        // 队列还压着 = **根本没写出去** ✗ → 问题在本端的写入线程 ✓
        // 一句话把范围砍一半，省得靠猜 ✓
        thread(name = "bsh-outlen-probe", isDaemon = true) {
            runCatching {
                Thread.sleep(1000)
                android.util.Log.i(
                    "BshBt",
                    "after 1s: pending out = " + BshNative.nativeOutLen(handle) + " byte(s)",
                )
            }
        }
        return true
    }

    /**
     * 请对端发一个文件过来（蓝牙下载）。
     *
     * 数据以 [Listener.onFileData] 一块块回来，结束是 [Listener.onFileEnd]。
     * 和上传一样，请求排进队列后要自己推一把，不能指望读循环。
     */
    /**
     * 让对端在它自己那边复制 / 移动（浏览对端文件 → 长按）。
     *
     * 结果异步回来，是个 FILE_OK 事件 → [Listener.onFileOk]。
     */
    fun requestFileCopy(from: String, to: String, moveIt: Boolean): Boolean {
        val h = handle
        if (h == 0L || !connected) return false
        // 和第 81 轮给 `requestFileList` 修的一样：**返回值不能吞** ✗
        // 非 0 = 引擎句柄已经不可用（`with_engine!` 的失败分支）✓
        // 吞掉它 → 界面以为"发出去了"，于是**等一个永远不会来的 FILE_OK** ✗
        val rc = BshNative.nativeFileCopy(h, from, to, moveIt)
        android.util.Log.i("BshBt", "nativeFileCopy($from -> $to, move=$moveIt) rc=$rc")
        if (rc != 0) return false
        flushPending()
        return true
    }

    fun requestFileGet(path: String, offset: Long = 0, length: Long = 0): Boolean {
        val h = handle
        if (h == 0L || !connected) return false
        // 同上：非 0 = 引擎不可用 ✓ 不能装作发出去了 ✗
        val rc = BshNative.nativeFileGet(h, path, offset, length)
        android.util.Log.i("BshBt", "nativeFileGet($path, off=$offset, len=$length) rc=$rc")
        if (rc != 0) return false
        flushPending()
        return true
    }

    /** 正在使用的引擎句柄（0 = 没连上）。文件上传要用它。 */
    fun engineHandle(): Long = handle

    // -----------------------------------------------------------------------
    // 会话保活 / 重连续接（协议 v2）
    //
    // 这几条只做三件事：判闸 → 调一个 native 方法 → 自己刷出箱。
    //
    // 「判闸」判的是**握手完成**（`handshaken`），不是 `connected`：
    // v1 执行端的解码器是白名单，收到未知的 `SESSION_*` 会**直接断开连接**，
    // 用户看到的是「一连上就掉线」。Rust 侧还按 `HELLO_OK.version` +
    // `attach_token` 长度再判一次（`keep_alive_available()`），这里是第一道。
    //
    // ⚠️ **附身令牌不经过 Kotlin**：它在 `HELLO_OK` 里下来之后一直留在
    // Rust 引擎内部，这里一个字节都拿不到、也不记日志。
    //
    // ⚠️ 每一条都必须自己调 `flushPending()`：引擎只负责排队，真正写 socket
    // 的是 `bsh-writer` 那个写入线程；读循环这时候正阻塞在 `read()` 上，
    // 指望它顺带送出去就会「终端安静时消息一直躺在 outbox 里」（踩过）。
    // -----------------------------------------------------------------------

    /**
     * 枚举执行端**还活着**的会话。
     *
     * 结果是异步的：`KIND_SESSION_INFO` 事件 → [Listener.onSessionInfo]。
     * 返回 false = **没排进发送队列**（没握手 / 这台执行端不支持保活），
     * 界面应当明说"协议侧还没接上"，而不是干等一个永远不会来的回复。
     */
    fun sessionList(): Boolean = sessionSend("sessionList") { h -> BshNative.nativeSessionList(h) }

    /**
     * 附回一个会话，并从 [fromSeq] 起补齐断线期间的输出。
     *
     * [fromSeq] 是「已经显示到哪」的**下一个字节序号**（第一次附传 0）。
     * 令牌由引擎自己带上（`HELLO_OK` 里那个）。
     */
    fun sessionAttach(id: String, fromSeq: Long = 0L): Boolean =
        sessionSend("sessionAttach") { h -> BshNative.nativeSessionAttach(h, id, fromSeq) }

    /** 从会话上**脱附**（会话继续跑：解释器、前台作业、输出落盘都不受影响）。 */
    fun sessionDetach(id: String): Boolean =
        sessionSend("sessionDetach") { h -> BshNative.nativeSessionDetach(h, id) }

    /** **真的**结束一个会话（解释器体面退出，不行再杀进程树）；日志保留。 */
    fun sessionKill(id: String): Boolean =
        sessionSend("sessionKill") { h -> BshNative.nativeSessionKill(h, id) }

    /** 清掉一个会话的**磁盘日志**（内存 ring 不动，会话也不受影响）。 */
    fun sessionClearLog(id: String): Boolean =
        sessionSend("sessionClearLog") { h -> BshNative.nativeSessionClearLog(h, id) }

    /**
     * 主动**新建**一条会话（`SESSION_NEW`）。
     *
     * [cols] / [rows] 传 0 表示用执行端自己的配置；[elevate] 是执行身份编码
     * （普通 0 / root 1 / shizuku 2），拿不到该身份时执行端会回 `Denied`。
     * 返回值与上面几条一样：true = 已排进发送队列（**不代表对端收到了**），
     * false = 没排进去（没握手，或这台执行端不支持保活）。
     *
     * 真正建成与否看回信：执行端先回 `SESSION_OK`（带着**这条新会话自己的**
     * 附身令牌），再回 `SESSION_INFO`。新会话是**未附着**状态，想切过去要
     * 另发一次 [sessionAttach]；那份令牌要按会话 id 记进本地表，否则客户端
     * 一断线就附不回来了。
     *
     * ★ 2026-10-07（用户要求：凭据可选、创建时选）★ [open]：
     * `true` ⇒ 请求执行端把这条会话建成**不要凭据**的 ✓ 任何设备都能附 ✓
     * （多设备共用一条会话 ✓）。`false` ⇒ 与以前完全一样 ✓。
     */
    fun sessionNew(cols: Int, rows: Int, elevate: Int, open: Boolean): Boolean =
        sessionSend("sessionNew") { h ->
            BshNative.nativeSessionNew(h, cols, rows, elevate, if (open) 1 else 0)
        }

    /**
     * 给一条会话**改名**（`SESSION_RENAME`）。
     *
     * 改的是执行端那份**共享**名称：别的设备/别的客户端连上来看到的也是它。
     * [name] 传空串 = 清除名称。
     *
     * 返回值与上面几条一样：true = 已排进发送队列（**不代表对端收到了**）。
     * 结果看回信：一条 `SESSION_INFO`（改名之后那条会话，含新名称）。
     *
     * ⚠️ **名称里不能有 TAB 或换行** —— 协议字段行按 TAB 分隔，带进去会把
     * 字段行拆坏。调用方必须先清洗（本项目的共享清洗在客户端那一层）。
     */
    fun sessionRename(id: String, name: String): Boolean =
        sessionSend("sessionRename") { h -> BshNative.nativeSessionRename(h, id, name) }

    /**
     * 六条会话命令共用的外壳：判闸 → 调 → 刷出箱。
     *（list / attach / detach / kill / clearLog / new）
     *
     * @param what 只用来拼日志前缀（**会话 id 会进日志**，但那不是凭据：
     *   它是执行端自己随机生成、经 `SESSION_LIST` 公开报出来的。
     *   **令牌一个字节都不进** ✗）
     */
    private fun sessionSend(what: String, call: (Long) -> Int): Boolean {
        val h = handle
        if (h == 0L || !handshaken) return false
        val rc = call(h)
        // 这一行同时给出三件事：操作名、rc、以及**这次用的是哪个令牌**。
        //
        // 第三样由引擎自己记账（`Engine::token_for` 边取边记）：`token_sha` 是
        // 令牌的 SHA-256 **前 8 个 hex 字符**（不可反推），`from` 说清它是
        // 「表里命中」还是「回落握手令牌」还是「两边都没有」。排查「明明带了
        // 令牌却被拒」这类问题时，**`from=` 是唯一能区分那两条路的东西** ——
        // 令牌本身不进 Kotlin，所以这行摘要只能由引擎给（见 `nativeLastTokenUse`）。
        //
        // 纪律：摘要里没有令牌本身，也没有它的任何可逆编码。
        Log.i(
            TAG,
            "BSH_SESSION $what rc=$rc " +
                runCatching { BshNative.nativeLastTokenUse(h) }.getOrDefault(""),
        )
        // 非 0 = 引擎根本没排（-1：不支持保活 / 句柄坏了）。**不能吞** ✗
        // 吞掉界面就会一直等一个不会来的回复（`requestFileList` 踩过同一个坑）。
        if (rc != 0) return false
        flushPending()
        return true
    }

    // -----------------------------------------------------------------------
    // 附身令牌的导出 / 导入
    //
    // 这一对是「客户端 App 被杀掉、过一会儿回来还能接回原来那个会话」
    // 的**唯一前提**：令牌只在握手那一次下来，进程一死引擎连同令牌一起没了，
    // 而执行端那边的会话还活着——不落盘就附不回去（服务端回 Unauthorized）。
    //
    // ⚠️ **纪律**：这两个方法**不写日志**（别在这里补 Log 行），返回值也
    // 不该被界面显示出来。落盘用客户端那套 `saveAttachToken` / `loadAttachToken`。
    // -----------------------------------------------------------------------

    /**
     * 导出当前附身令牌的 **hex** 形式（给上层落盘）。
     *
     * **空串 = 还没有令牌**：没握手、没连上（句柄为 0），或者这台执行端
     * 根本不支持保活。空串是正常状态，不是错误；调用方据此决定「不存」即可。
     */
    fun sessionExportToken(): String {
        val h = handle
        if (h == 0L) return ""
        // `runCatching`：引擎层只会返回字符串，但把一次 JNI 异常变成
        // 「没有令牌」比让界面崩掉好（这里没有任何可恢复的动作）。
        return runCatching { BshNative.nativeSessionExportToken(h) }.getOrDefault("")
    }

    /**
     * 把落盘过的令牌写回引擎（下次 `ATTACH` / `DETACH` / `KILL` 用它）。
     *
     * **只有一处用得上**：客户端自己重启、但执行端那边的会话还活着。
     * 正常握手路径下令牌由 `HELLO_OK` 自动带上，不需要调它。
     *
     * **调用顺序无关**：引擎句柄是 [start] 里才建出来的，所以句柄还不存在时
     * 这里只把它记下来（[pendingAttachToken]），等 [start] 补写进去。
     *
     * 返回 false = 引擎当场拒了（长度不是 32 字节 / 不是合法 hex）——
     * **上层应当把存下来的那份丢掉**，别反复重试一个永远不会成功的值。
     * 句柄还不存在时返回 false，但那**不是**"值不对"，上层别据此删掉它。
     */
    fun sessionImportToken(token: String): Boolean {
        val h = handle
        if (h == 0L) {
            // 还没 start()：先记下，等引擎建出来再写。
            pendingAttachToken = token
            return false
        }
        val rc = runCatching { BshNative.nativeSessionImportToken(h, token) }.getOrDefault(-1)
        // 注意：这一行只报成败，**不含令牌**。
        Log.i(TAG, "BSH_SESSION importToken rc=$rc")
        return rc == 0
    }

    /**
     * 导出**整张会话令牌表**（每条会话一份凭据，给上层落盘）。
     *
     * 与 [sessionExportToken] 的区别：那个只管本次连接那条自动会话，这个还
     * 包含**主动新建**的会话——它们各有自己的一份令牌。不落盘的话，用户新建
     * 的会话在杀掉 App 之后就附不回去（服务端回 `bad attach token`）。
     *
     * 格式：每行 `id:hex`，行间换行，末尾不带换行，按 id 排序，与客户端
     * `SharedPreferences` 里的 `session_tokens` 一致。
     *
     * **空串 = 没什么可存的**（句柄无效，或表本来就是空的）——正常状态，
     * 调用方据此决定「不覆盖本地那份」即可，不要当成错误。
     */
    fun sessionTokenTableExport(): String {
        val h = handle
        if (h == 0L) return ""
        return runCatching { BshNative.nativeSessionTokenTableExport(h) }.getOrDefault("")
    }

    /**
     * 把落盘过的整张表**合并**回引擎（同 id 覆盖，绝不清空已有的）。
     *
     * 「合并」很关键：握手时引擎里已经装着本次连接那条自动会话的令牌，
     * 导入不能把它冲掉。
     *
     * ⚠️ **必须在握手之后、第一次 `ATTACH` 之前调用**：这张表的键是执行端
     * 下发的会话 id，晚于 attach 就白导了。也正因为要求在握手之后，这里不像
     * [sessionImportToken] 那样需要 pending——调用时引擎句柄一定已经存在。
     *
     * 返回收下的条数（`>= 0`，全是坏行时是 0）；句柄不存在时返回 -1。
     * 引擎逐行容错，坏行跳过，不因为一行脏数据丢掉整张表。
     */
    fun sessionTokenTableImport(table: String): Int {
        val h = handle
        if (h == 0L) return -1
        val rc = runCatching { BshNative.nativeSessionTokenTableImport(h, table) }.getOrDefault(-1)
        // 注意：这一行只报条数，**不含任何令牌**。
        Log.i(TAG, "BSH_SESSION tokenTableImport rows=$rc")
        return rc
    }

    /**
     * 对端设备的**蓝牙地址**。
     *
     * 走 WiFi 时也是它——蓝牙地址是设备的稳定标识，比 IP 靠谱得多
     * （IP 会变、会有多张网卡）。用户靠它确认「就是这台设备」。
     */
    fun peerAddress(): String = deviceAddr

    /**
     * 对端设备名。
     *
     * 取设备自己的蓝牙名，**和这次走哪条链路无关**：走 WiFi 时也显示设备名，
     * 界面才不会变成一串 IP。
     */
    fun peerName(): String = deviceName

    /** 这次实际用的**链路**（`bt DC:6A:...` / `tcp 192.168.10.7:8900`）。 */
    fun linkLabel(): String = transport.label

    /**
     * 这条链路对端的 IP；蓝牙链路或没连上时是空串。
     *
     * 界面把它显示在设备行的**右边**——只在有值时显示。
     */
    fun linkHost(): String = transport.host

    /**
     * 排队一条命令，返回它的 id；未连接时返回 -1。
     *
     * 判 `handshaken` 而不是 `connected`：后者在 HelloOk 之后才置位，但这条
     * 命令要是抢在 HELLO 前写出去，服务端一样会拒（握手前只认 HELLO）。
     */
    fun sendCommand(command: String, timeoutMs: Int = 0): Int {
        val engine = handle
        if (engine == 0L || !handshaken) return -1
        val id = BshNative.nativeExec(engine, command, timeoutMs)
        requestFlush()
        return id
    }

    /** 请求服务端杀掉该 id 的进程树。 */
    fun cancel(id: Int) {
        val engine = handle
        if (engine == 0L || !handshaken) return
        BshNative.nativeCancel(engine, id)
        requestFlush()
    }

    /**
     * 保活探测。
     *
     * **握手前绝不能发**：保活是定时触发的，重连窗口里正好轮到一次就会抢在
     * `HELLO` 前面写出去，服务端只认 HELLO，于是报「expected HELLO, got PING」
     * 直接断开——表现出来就是「有概率连不上」，而且服务端连日志都没有。
     */
    fun ping(): Int {
        val engine = handle
        if (engine == 0L || !handshaken) return -1
        val id = BshNative.nativePing(engine)
        requestFlush()
        return id
    }

    /**
     * 终端模式：把原始按键字节写进远端 stdin。
     *
     * 用 id 0 是刻意的——终端模式下客户端不发 `Exec`，服务端的当前关联 id
     * 保持为 0，输出也就带着 0 回来。
     *
     * **握手前一律丢掉**：那时候还没有会话，发出去就是「expected HELLO,
     * got STDIN」，白白把这次连接毁掉。
     */
    fun sendRaw(bytes: ByteArray) {
        if (bytes.isEmpty()) return
        if (!handshaken) return
        val engine = handle
        if (engine == 0L) return
        BshNative.nativeStdin(engine, 0, bytes)
        requestFlush()
    }

    /**
     * 告诉服务端终端窗口变了，远端全屏程序会跟着重排。
     *
     * **握手完成前不能发**：`HELLO` 必须是这条连接上的第一条消息（服务端拿它
     * 鉴权），抢先发一条 `RESIZE` 会被直接拒掉——报「expected HELLO, got
     * RESIZE」，整条连接作废，而且服务端**连日志都不会留**（会话还没建）。
     *
     * 视图的尺寸回调任何时候都可能触发（重连窗口里键盘一弹就中），所以要挡
     * 在这里：先记下来，握手成功后补发（见 [dispatch] 的 HelloOk 分支）。
     */
    fun sendResize(cols: Int, rows: Int) {
        if (!handshaken) {
            pendingResize = cols to rows
            return
        }
        val engine = handle
        if (engine == 0L) return
        BshNative.nativeResize(engine, 0, cols, rows)
        requestFlush()
    }

    /** 道别并关闭 socket。可重复调用。 */
    fun close() {
        if (closing) return
        closing = true
        val engine = handle
        // 没握手成功就别发 BYE 了：那会让服务端报「expected HELLO, got BYE」，
        // 明明只是一次没连上的取消动作。
        if (engine != 0L && handshaken) {
            runCatching { BshNative.nativeBye(engine, "user closed the session") }
            requestFlush()
        }
        runCatching { transport.close() }
    }

    /** 当前是否已拿到本链接所需的蓝牙权限。 */
    fun hasPermissions(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return context.checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED
    }
}
