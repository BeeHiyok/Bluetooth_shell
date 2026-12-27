package com.bshell.sender

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothSocket
import android.util.Log
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.util.UUID

/**
 * 一条到执行端的**字节链路**。
 *
 * 协议本身完全不知道底下是什么：它只是一条流上的一串帧，所以蓝牙和 WiFi
 * 只是同一件事的两种实现。把这一层抽出来，会话状态机（握手、重连、出箱刷新、
 * 身份切换）就只有一份，两条链路共用。
 *
 * 线程约定：`connect` 在**连接线程**上调用；连接建立后 `input` / `output`
 * 可以跨线程用（Link 里的写操作都在 `synchronized(this)` 里）。
 */
interface ShellTransport {
    /** 状态栏和终端里显示的链路名，例如 `bt DC:6A:...` / `tcp 192.168.10.7:8899`。 */
    val label: String

    /**
     * 建链。内部自带重试，每次都重新解析一遍对端地址。
     *
     * @param onRetrying 第 n 次重试（从 2 开始）时回调，用来更新界面文字。
     * @throws IOException 重试用尽仍然失败。
     */
    fun connect(onRetrying: (attempt: Int, total: Int) -> Unit)

    /** 建链之后才有值。 */
    val input: InputStream?
    val output: OutputStream?

    /**
     * 这条链路对端的 IP，没有就返回空串。
     *
     * 界面只在**确实知道是哪台设备的 IP** 时才显示它：蓝牙链路没有 IP，
     * 没连上时也无从得知。显示错的设备比不显示更糟。
     */
    val host: String get() = ""

    fun close()
}

/** 重试次数与退避：蓝牙和 WiFi 共用一套。 */
internal const val CONNECT_ATTEMPTS = 3
internal const val RETRY_BACKOFF_MS = 400L

/**
 * 蓝牙 RFCOMM（SPP）链路。
 *
 * 安卓没有 `AF_BTH`，蓝牙这条只能走 Kotlin 的 `BluetoothSocket`——Rust 那边
 * 的 `bt.rs` 只在 Windows 上用。
 */
class BluetoothTransport(
    private val device: BluetoothDevice,
    private val uuid: UUID,
) : ShellTransport {

    private var socket: BluetoothSocket? = null

    @Volatile
    private var closed = false

    /** 本次连接已经尝试了几次；重试用尽时界面会把它显示出来。 */
    var attempts = 0
        private set

    override val label: String
        get() = "bt ${device.address}"

    override val input: InputStream?
        get() = socket?.inputStream

    override val output: OutputStream?
        get() = socket?.outputStream

    override fun connect(onRetrying: (Int, Int) -> Unit) {
        // 设备发现会严重拖慢 RFCOMM 连接，甚至让连接直接失败，所以连接前先关掉。
        val adapter = BluetoothAdapter.getDefaultAdapter()
        if (adapter != null && adapter.isDiscovering) {
            runCatching { adapter.cancelDiscovery() }
        }

        var lastError: IOException? = null
        attempts = 0
        for (attempt in 1..CONNECT_ATTEMPTS) {
            if (closed) throw IOException("cancelled")

            attempts = attempt
            // 已配对就走安全通道（有蓝牙层加密）；**没配对就走不安全通道**——
            // 那条通道不要求链路已认证，所以系统不会弹配对确认框。
            // 无头执行端（电视盒子、车机、开发板）上没人能点那个框，
            // 走安全通道等于永远连不上。协议里的 token 校验仍然兜着认证。
            val candidate = if (device.bondState == BluetoothDevice.BOND_BONDED) {
                device.createRfcommSocketToServiceRecord(uuid)
            } else {
                device.createInsecureRfcommSocketToServiceRecord(uuid)
            }
            try {
                candidate.connect()
                socket = candidate
                if (attempt > 1) {
                    Log.i(TAG, "connected on attempt $attempt")
                }
                return
            } catch (e: IOException) {
                runCatching { candidate.close() }
                lastError = e
                Log.w(TAG, "connect attempt $attempt/$CONNECT_ATTEMPTS failed: ${e.message}")
                if (attempt < CONNECT_ATTEMPTS && !closed) {
                    onRetrying(attempt + 1, CONNECT_ATTEMPTS)
                    try {
                        Thread.sleep(RETRY_BACKOFF_MS * attempt)
                    } catch (interrupted: InterruptedException) {
                        Thread.currentThread().interrupt()
                        throw IOException("cancelled")
                    }
                }
            }
        }
        Log.w(TAG, "giving up after $attempts attempts")
        throw lastError ?: IOException("connect failed")
    }

    override fun close() {
        closed = true
        runCatching { socket?.close() }
        socket = null
    }

    private companion object {
        const val TAG = "BshBtLink"
    }
}

/**
 * 「自动」模式：先试 [primary]，不行再退到 [secondary]。
 *
 * 用在「有 WiFi 地址就走 WiFi」这条策略上：WiFi 快得多，但执行端可能没开
 * WiFi 通道、地址也可能过期。退到蓝牙总比连不上强——而且**用户看得见**
 * 最后走的是哪条（状态栏显示的就是真正那条链路的 label）。
 */
class FallbackTransport(
    private val primary: ShellTransport,
    private val secondary: ShellTransport,
) : ShellTransport {

    private var active: ShellTransport? = null

    /** 最后真正连上的那条。 */
    val used: ShellTransport? get() = active

    /** 是不是退到了备用链路。 */
    val fellBack: Boolean get() = active === secondary

    override val label: String
        get() = active?.label ?: primary.label

    override val host: String
        get() = active?.host.orEmpty()

    override val input: InputStream?
        get() = active?.input

    override val output: OutputStream?
        get() = active?.output

    override fun connect(onRetrying: (Int, Int) -> Unit) {
        try {
            primary.connect(onRetrying)
            active = primary
            return
        } catch (e: IOException) {
            Log.w(TAG, "${primary.label} 连不上（${e.message}），改用 ${secondary.label}")
        }
        secondary.connect(onRetrying)
        active = secondary
    }

    override fun close() {
        runCatching { primary.close() }
        runCatching { secondary.close() }
        active = null
    }

    private companion object {
        const val TAG = "BshTransport"
    }
}

/**
 * WiFi（TCP）链路。
 *
 * 执行端那边的 WiFi 通道跑的是**同一个**会话函数（`WifiListener` 每条连接
 * 直接调 `serve`），所以常驻 shell、PTY、文件传输、身份切换在这条路上全都
 * 已经能用——不需要新协议，只是换一条流。
 *
 * 相比蓝牙：带宽高得多（交互式终端不再有回显延迟），而且不要求配对。
 */
class TcpTransport(
    /** 对端 IP。直接覆盖接口属性——写成 `get() = this.host` 会自己递归自己。 */
    override val host: String,
    private val port: Int,
) : ShellTransport {

    private var socket: Socket? = null

    @Volatile
    private var closed = false

    var attempts = 0
        private set

    override val label: String
        get() = "tcp $host:$port"

    override val input: InputStream?
        get() = socket?.inputStream

    override val output: OutputStream?
        get() = socket?.outputStream

    override fun connect(onRetrying: (Int, Int) -> Unit) {
        var lastError: IOException? = null
        attempts = 0
        for (attempt in 1..CONNECT_ATTEMPTS) {
            if (closed) throw IOException("cancelled")
            attempts = attempt
            // 每次都新建一个 Socket：失败过的 Socket 不能重连。
            val candidate = Socket()
            try {
                // 连接超时不能太长——地址填错时用户要等得起。
                candidate.connect(InetSocketAddress(host, port), CONNECT_TIMEOUT_MS)
                // 终端是交互式的，小包必须立刻发出去（Nagle 会攒包，手感发黏）。
                candidate.tcpNoDelay = true
                socket = candidate
                if (attempt > 1) Log.i(TAG, "connected on attempt $attempt")
                return
            } catch (e: IOException) {
                runCatching { candidate.close() }
                lastError = e
                Log.w(TAG, "tcp attempt $attempt/$CONNECT_ATTEMPTS failed: ${e.message}")
                if (attempt < CONNECT_ATTEMPTS && !closed) {
                    onRetrying(attempt + 1, CONNECT_ATTEMPTS)
                    try {
                        Thread.sleep(RETRY_BACKOFF_MS * attempt)
                    } catch (interrupted: InterruptedException) {
                        Thread.currentThread().interrupt()
                        throw IOException("cancelled")
                    }
                }
            }
        }
        throw lastError ?: IOException("connect failed")
    }

    override fun close() {
        closed = true
        runCatching { socket?.close() }
        socket = null
    }

    private companion object {
        const val TAG = "BshTcpLink"
        const val CONNECT_TIMEOUT_MS = 6000
    }
}
