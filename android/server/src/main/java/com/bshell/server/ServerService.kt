package com.bshell.server

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothServerSocket
import android.bluetooth.BluetoothSocket
import android.content.Intent
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import java.io.IOException
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * 常驻的执行端服务。
 *
 * 保活靠四件事，缺一不可：
 *
 * 1. **前台服务**（带常驻通知）——这是最主要的一道防线，系统不会随便回收。
 * 2. **`stopWithTask=false`**——从最近任务里划掉界面也不停服务。
 * 3. **`START_STICKY`**——真被杀了，系统会尝试重新拉起。
 * 4. **PARTIAL_WAKE_LOCK**——防止息屏后 CPU 睡下去导致蓝牙连接断掉。
 *
 * 另外界面里提供「申请免电池优化」的入口；国产 ROM 还需要用户在系统设置里
 * 手动允许自启动，这一步没有 API 能做。
 *
 * 蓝牙监听必须在这一层：安卓**不支持 `AF_BTH` socket**，RFCOMM 服务端只有
 * `BluetoothServerSocket` 这一个入口（`listenUsingRfcommWithServiceRecord`
 * 同时会把 SDP 记录注册出去）。协议和执行在 Rust 侧（`bshell-androidd`）。
 */
class ServerService : Service() {

    companion object {
        const val TAG = "BshServer"
        const val ACTION_START = "com.bshell.server.START"
        const val ACTION_STOP = "com.bshell.server.STOP"

        /**
         * 服务**此刻**在不在这个进程里跑着（由 onCreate / onDestroy 维护）。
         *
         * 为什么界面不能只看 SharedPreferences 里那个 `enabled` 位 ✗
         * （用户 2026-10-05 报："服务好像默认就开始监听了，主页却写着服务未启动" ✓）：
         * 那个位是**上一次写入时的快照** ✓，而执行端会被开机自启（BootReceiver ✓）、
         * adb 广播（CmdReceiver ✓）、系统回收后重建前台服务等路径拉起 ✓ ——
         * 界面若在它写入之前读了一次 ✗，标签就会一直停在「服务未启动」上 ✗
         * （服务和 Activity 在**同一个进程**里 ✓ 所以这个标记是权威的 ✓）
         */
        @Volatile
        var isRunning: Boolean = false
            private set

        /** WiFi 通道：独立于蓝牙，可以只开它、也可以两个都开。 */
        const val ACTION_WIFI_START = "com.bshell.server.WIFI_START"
        const val ACTION_WIFI_STOP = "com.bshell.server.WIFI_STOP"
        const val EXTRA_WIFI_PORT = "wifi_port"
        const val DEFAULT_WIFI_PORT = 8899

    /** 终端通道默认端口。文件传输用 8899，终端用 8900。 */
    const val DEFAULT_WIFI_TERMINAL_PORT = 8900

        /** WiFi 通道的偏好项。 */
        const val KEY_WIFI_ENABLED = "wifi_enabled"
        const val KEY_WIFI_PORT = "wifi_port"

    /** **终端通道**的端口。和文件传输分开，互不干扰。 */
    const val KEY_WIFI_TERMINAL_PORT = "wifi_terminal_port"

    // -----------------------------------------------------------------------
    // 保活会话（v2）的偏好位
    //
    // 这两个位**只在这里读**，界面由发送端那边做。默认值是照着用户的要求定的：
    // 「要能保活的」⇒ 总开关默认**开**；特权会话不保活默认**关**（= 特权也保活）。
    // -----------------------------------------------------------------------

    /**
     * 「会话保活」总开关。**默认开。**
     *
     * 开 = 链路断开只脱附，会话（解释器、前台作业、输出）继续在执行端跑，
     * 重连时附回去并补齐断线期间的输出。
     *
     * ⚠️ 这一位**不影响**「保留不上限」：会话数量没有上限、没有 TTL、
     * 没有 LRU 淘汰（用户明确要求）。唯一的出口是用户显式清理
     * （[ACTION_SESSIONS_KILL] 或客户端的「结束会话」）。
     */
    const val KEY_SESSION_KEEPALIVE = "session_keepalive"

    /**
     * 「特权（root / Shizuku）会话不保活」。**默认关。**
     *
     * 开 = 提权出来的会话**跟着链路一起走**，断开即结束——
     * 用户要的是「提权出来的东西别在我看不见的地方一直留着」。
     */
    const val KEY_NO_KEEPALIVE_PRIVILEGED = "no_keepalive_privileged"

    /**
     * 单个会话内存 ring 的上限（字节）。0 = 用执行核默认的 512 KiB。
     *
     * **这是唯一的一个上限**——为了保护内存。完整历史在日志文件里，
     * 而日志文件不设上限。
     */
    const val KEY_SESSION_RING_BYTES = "session_ring_bytes"

    /**
     * 一键清理全部保活会话。给界面和 adb 用。
     *
     * 「不设上限」配的就是这个出口：不自动淘汰，但用户想清就能清。
     */
    const val ACTION_SESSIONS_KILL = "com.bshell.server.SESSIONS_KILL"

    /** 存活会话的上报前缀（汇总一行 + 每会话一行）。 */
    const val SESSION_TAG = "BSH_SESSION"
    const val SESSIONS_TAG = "BSH_SESSIONS"

        /**
         * 用 adb 改配置，**不用碰屏幕**。
         *
         * 无头设备（电视盒子、车机、开发板）重启之后没人能去点界面，
         * 全靠这条命令把 token / 模式 / 工作目录灌进去。
         */
        const val ACTION_CONFIG = "com.bshell.server.CONFIG"

        /**
         * 把当前状态打一行到 logcat，方便脚本和调试读取。
         *
         * 状态行的前缀固定是 [STATUS_TAG]，脚本按它 grep 就行。
         */
        const val ACTION_STATUS = "com.bshell.server.STATUS"
        const val STATUS_TAG = "BSH_STATUS"

        /**
         * WiFi 通道的长期句柄（0 = 没开）。
         *
         * 放在 companion 里而不是实例字段：Activity 要能直接问「端口是多少、
         * 现在几条连接」来刷新界面，服务是单例，这样最省事。
         * 蓝牙那边正相反——每条连接新建一个句柄。
         */
        @Volatile
        private var wifiHandle: Long = 0L
    /** 终端通道的句柄。默认**复用**文件通道那个（见 [startWifiTerminal]）。 */
    private var wifiTerminalHandle: Long = 0L

    /**
     * 上面那个句柄是不是**借来的**（= `wifiHandle`）。
     *
     * 借来的就**不能 free** ✗ —— 它归文件通道管；释放了文件通道会跟着废掉。
     */
    private var wifiTerminalBorrowed = false

        /** 当前 WiFi 端口，0 = 没开。 */

    /** 终端通道端口，0 = 没开。 */
    fun wifiTerminalPort(): Int =
        if (wifiTerminalHandle == 0L) 0 else BshNative.nativeWifiTerminalPort(wifiTerminalHandle)
        fun wifiPort(): Int =
            if (wifiHandle == 0L) 0 else BshNative.nativeWifiPort(wifiHandle)

        /** 当前 WiFi 连接数。 */
        fun wifiConnections(): Int =
            if (wifiHandle == 0L) 0 else BshNative.nativeWifiConnections(wifiHandle)

        /** 蓝牙串口协议（SPP），和 Windows 服务端、发送端用的是同一个 UUID。 */
        val SPP_UUID: UUID = UUID.fromString("00001101-0000-1000-8000-00805f9b34fb")

        /**
         * 注册到 SDP 里的服务名，别的设备搜索时看到的就是它。
         *
         * 用 ASCII：SDP 名字要跨协议栈（Windows / BlueZ / 安卓）走，
         * 中文在不同栈上的编码处理不一致。客户端是按 UUID 找服务的，不受影响。
         */
        const val SERVICE_NAME = "Bluetooth Command Server"

        private const val CHANNEL_ID = "bsh-server"
        private const val NOTIFICATION_ID = 1

        const val PREFS = "bsh-server"
        const val KEY_ENABLED = "enabled"
        const val KEY_TOKEN = "token"
        const val KEY_AS_ROOT = "as_root"
        /** 用 Shizuku 提权（免 root）。和 as_root 是两种独立方式，同时开时 root 优先。 */
        const val KEY_USE_SHIZUKU = "use_shizuku"
        const val KEY_SU_PATH = "su_path"
        const val KEY_MODE = "mode"
        const val KEY_CWD = "cwd"

        /**
         * 是否允许**未配对**的设备接入。
         *
         * 默认开。原因是无头设备（电视盒子、车机、开发板）上没人能点系统的
         * 配对确认框——那种情况下「要求先配对」等于「永远连不上」。
         * 关掉之后走安全通道，必须两端已配对才能连。
         */
        const val KEY_ALLOW_UNPAIRED = "allow_unpaired"

        /** 写回蓝牙的轮询间隔：够快（3ms）又不烧 CPU。 */
        private const val WRITER_POLL_MS = 3L

        /** 蓝牙读的超时：醒来重查会话状态的间隔。 */
        private const val SESSION_POLL_MS = 500L

        private const val MAX_LOG_LINES = 400
        private val logLines = ArrayDeque<String>()

        /** 界面用这个拿日志快照。 */
        fun logSnapshot(): List<String> = synchronized(logLines) { logLines.toList() }

        fun clearLog() = synchronized(logLines) { logLines.clear() }

        internal fun appendLog(line: String) {
            Log.i(TAG, line)
            synchronized(logLines) {
                logLines.addLast(line)
                while (logLines.size > MAX_LOG_LINES) logLines.removeFirst()
            }
        }
    }

    private val running = AtomicBoolean(false)
    private var serverSocket: BluetoothServerSocket? = null
    private var wakeLock: PowerManager.WakeLock? = null


    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        // 界面据此显示"服务在跑"（见 companion 里 isRunning 那段注释）
        isRunning = true
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // 前台服务可能因为权限没给而抛 SecurityException（见 manifest 里
        // CHANGE_NETWORK_STATE 那段说明）。**不接住的话整个进程会被干掉**，
        // 用户看到的是「点了启动没反应」，日志里一条崩栈——很难查。
        return try {
            handleStart(intent)
        } catch (e: SecurityException) {
            appendLog("启动前台服务被系统拒绝：${e.message}")
            appendLog("请检查蓝牙权限是否已授予（设置 → 应用 → 权限 → 附近的设备）")
            START_NOT_STICKY
        }
    }

    private fun handleStart(intent: Intent?): Int {
        // **只要是被 startForegroundService 拉起来的，就必须在 5 秒内调
        // startForeground()**，否则系统直接抛 ForegroundServiceDidNotStart
        // InTimeException 把进程干掉。
        //
        // 以前只有「启动监听」和「开 WiFi 通道」两条路会调它，而
        // `bsh.status` / `bsh.config` 这类「查询」动作是**直接 return 的**——
        // 于是用 adb 查一次状态就崩一次，而且崩在系统层，日志里只有一行
        // 看不出所以然。放在最前面，谁都漏不掉。
        //
        // 重复调用是安全的（同一个通知 id，系统按幂等处理）。
        if (intent?.action != ACTION_STOP) {
            startForeground(NOTIFICATION_ID, buildNotification())
        }
        when (intent?.action) {
            ACTION_STOP -> {
                stopEverything()
                stopSelf()
                return START_NOT_STICKY
            }
            // WiFi 通道是**独立的**：开着它不影响蓝牙，反之亦然。
            // 它有自己的长生命周期句柄（蓝牙那条是每次连接新建一个）。
            ACTION_WIFI_START -> {
                startForeground(NOTIFICATION_ID, buildNotification())
                startWifi(intent.getIntExtra(EXTRA_WIFI_PORT, DEFAULT_WIFI_PORT))
                return START_STICKY
            }
            ACTION_WIFI_STOP -> {
                stopWifi()
                return START_STICKY
            }
            // adb 改配置：无头设备重启后全靠它，不用碰屏幕。
            ACTION_CONFIG -> {
                applyConfigFromIntent(intent)
                return START_STICKY
            }
            // adb 查状态：打一行机器可读的日志，脚本 grep 它。
            ACTION_STATUS -> {
                reportStatus()
                return START_STICKY
            }
            // 一键清理全部保活会话。
            //
            // 「会话数量不上限」配的就是这个出口：执行端**不自动淘汰**任何
            // 会话（没有数量上限、没有 TTL），想清只能人来点。
            // 无头设备上点不到界面，所以这条也得能用 adb 触发。
            ACTION_SESSIONS_KILL -> {
                val n = BshNative.nativeSessionsKillAll()
                appendLog("已清理 $n 个保活会话")
                reportSessions()
                return START_STICKY
            }
            else -> {
                // 前台服务必须在 5 秒内 startForeground，否则系统会直接杀。
                startForeground(NOTIFICATION_ID, buildNotification())
                prefs().edit().putBoolean(KEY_ENABLED, true).apply()
                acquireWakeLock()
                if (!running.getAndSet(true)) {
                    // ★ 先把保活会话表配好，再开始接受连接。
                    //   必须在 acceptLoop 之前：蓝牙那边每条连接都会新建一个
                    //   运行时，运行时建的时候就要拿到**同一张**表。
                    configureSessions()
                    ServerService.appendLog("服务已启动（执行核 ${BshNative.nativeServerVersion()}）")
                    thread(name = "bsh-accept") { acceptLoop() }
                } else {
                    // 服务已经在跑，但开关可能刚被改过（UI 或 adb）——
                    // 每次 start 都重新灌一遍，省得用户改了开关要重启服务。
                    configureSessions()
                }
            }
        }
        // 被系统杀掉后自动重来——保活的第三道防线。
        return START_STICKY
    }

    // -----------------------------------------------------------------------
    // WiFi 通道（和蓝牙完全独立）
    // -----------------------------------------------------------------------

    private fun startWifi(port: Int) {        if (wifiHandle != 0L) {
            ServerService.appendLog("WiFi 通道已经在跑（端口 ${wifiPort()}）")
            return
        }
        val p = prefs()
        val handle = BshNative.nativeServerNew()
        BshNative.nativeServerSetLog(handle, logFilePath())
        // 会话目录和开关：和 setLog 一样，运行中调用只影响下一次 start。
        configureSessions(handle)
        // **先把地址和身份塞进去，再起监听。**
        //
        // 每个监听器启动时都会构建一份运行时配置，`net_addrs` / 设备身份
        // 是**那一刻**从 Rust 静态变量里读的。要是先起监听再报地址，
        // 配置里就永远定格成"没有地址"——之后握手时 NetInfo 一次都发不
        // 出去，客户端收不到地址也收不到设备身份（实测踩过，症状极其迷惑）。
        val intendedTerminalPort = p.getInt(KEY_WIFI_TERMINAL_PORT, DEFAULT_WIFI_TERMINAL_PORT)
        publishNetInfo(port, intendedTerminalPort)
        val actual = BshNative.nativeWifiStart(
            handle,
            p.getString(KEY_TOKEN, "") ?: "",
            p.getBoolean(KEY_AS_ROOT, false),
            p.getString(KEY_SU_PATH, "") ?: "",
            p.getInt(KEY_MODE, 0),
            p.getString(KEY_CWD, "") ?: "",
            port,
            false,
            if (ShizukuShell.hasPermission()) ShizukuShell.rishPath(this).orEmpty() else "",
        )
        if (actual <= 0) {
            ServerService.appendLog("WiFi 通道开启失败（端口 $port，可能被占用）")
            BshNative.nativeServerFree(handle)
            return
        }
        wifiHandle = handle
        // 终端通道用**另一个端口**：同一个开关，两个监听器。
        //
        // 传大文件时那几十条连接都挤在文件通道上排队，终端如果和它们共用一个
        // accept 队列，敲一个字符要等半天。分成两个端口就互不干扰了。
        startWifiTerminal(p.getInt(KEY_WIFI_TERMINAL_PORT, DEFAULT_WIFI_TERMINAL_PORT))
        publishNetInfo(actual, wifiTerminalPort())
        ServerService.appendLog("WiFi 通道已开启，端口 $actual；收到文件存到 /sdcard/Download/BluetoothShell")
    }

    /**
     * 把本机地址和两个 WiFi 端口报给 Rust，握手时会转给客户端。
     *
     * **这一步是「连上蓝牙就自动填好 WiFi 地址」的关键**：蓝牙不给 IP，
     * 客户端自己无从得知执行端在哪；执行端当然知道，顺手报一声最省事。
     *
     * 两个端口各报各的：文件传输用 `port`，终端会话用 `terminalPort`。
     */
    private fun publishNetInfo(port: Int, terminalPort: Int) {
        val addrs = localIpv4List().joinToString(",")
        BshNative.nativeSetNet(addrs, port, terminalPort)
        // 顺带把**本机蓝牙身份**报上去：客户端用 IP 直连时不知道对面是哪台
        // 机器，靠这个把设备行显示成真实的设备名和蓝牙地址。
        val (name, address) = localBluetoothIdentity()
        BshNative.nativeSetDeviceIdentity(name, address)
        // ★ 顺手把"我在局域网的哪个地址 + 端口"广播出去 ✓（用户 2026-10-04 要的：
        //   客户端**扫描时**就要能看到 IP ✓）—— 端口变了会自动重注册 ✓ 见 NsdAdvertiser ✓
        NsdAdvertiser.publish(this, port, terminalPort, address)
        // ★ 第二条路：BLE 广播（用户 2026-10-04 要的，两条都做 ✓）
        // mDNS 在**AP 隔离**的网络里到不了对端 ✗（实测 ✓ 见 docs/miuix-progress.md §25.3），
        // 而 BLE 不依赖局域网 ✓ —— 包里放 IP + 两个端口 + 蓝牙地址 ✓（18 字节 ✓ 塞得下 ✓）
        val ipv4 = localIpv4List().firstOrNull { it.startsWith("192.168.") || it.startsWith("10.") }
            ?: localIpv4List().firstOrNull() ?: ""
        BleAdvertiser.publish(this, ipv4, port, terminalPort, address)
        if (port > 0 || terminalPort > 0) {
            val shown = if (addrs.isEmpty()) "(无)" else addrs
            ServerService.appendLog(
                "上报本机：$shown（文件 $port，终端 $terminalPort）；" +
                    "蓝牙 $name / ${address.ifEmpty { "(未取到)" }}"
            )
        }
    }

    /**
     * 本机蓝牙名和地址。
     *
     * **地址优先走系统设置**（`Settings.Secure` / `Settings.Global`）——那是
     * 正规接口，不用起进程。普通应用默认读不到（值是 null），
     * 但只要有权限就直接拿到了。读不到才逐级降级：
     *
     *  1. `Settings.Secure` / `Settings.Global`
     *  2. `BluetoothAdapter.getAddress()`——**必须校验**：新版本安卓上它返回
     *     固定的 `02:00:00:00:00:00`，那是假值，宁可当没读到
     *  3. root / Shizuku 跑一次 `settings get secure bluetooth_address`
     *  4. 都拿不到就返回空串——**界面显示成空，不瞎编一个地址**
     */
    private fun localBluetoothIdentity(): Pair<String, String> {
        var name = runCatching {
            android.bluetooth.BluetoothAdapter.getDefaultAdapter()?.name
        }.getOrNull().orEmpty()
        if (name.isBlank()) {
            name = runCatching {
                android.provider.Settings.Secure.getString(contentResolver, "bluetooth_name")
            }.getOrNull().orEmpty()
        }

        var address = readBluetoothAddressFromSettings()
        if (address.isEmpty()) {
            val viaAdapter = runCatching {
                android.bluetooth.BluetoothAdapter.getDefaultAdapter()?.address
            }.getOrNull().orEmpty()
            // 假地址一律当没读到。
            if (looksLikeMac(viaAdapter)) address = viaAdapter.uppercase()
        }
        if (address.isEmpty()) {
            address = readBluetoothAddressViaShell()
        }
        return Pair(name, address)
    }

    /** 从系统设置里读蓝牙地址；读不到返回空串。 */
    private fun readBluetoothAddressFromSettings(): String {
        for (key in listOf("bluetooth_address", "bluetooth_address_2")) {
            val secure = runCatching {
                android.provider.Settings.Secure.getString(contentResolver, key)
            }.getOrNull().orEmpty()
            if (looksLikeMac(secure)) return secure.uppercase()
            val global = runCatching {
                android.provider.Settings.Global.getString(contentResolver, key)
            }.getOrNull().orEmpty()
            if (looksLikeMac(global)) return global.uppercase()
        }
        return ""
    }

    /** 借 root 跑一次 settings。没有 root 就返回空串。 */
    private fun readBluetoothAddressViaShell(): String = runCatching {
        val process = ProcessBuilder("su", "-c", "settings get secure bluetooth_address")
            .redirectErrorStream(true)
            .start()
        val out = process.inputStream.bufferedReader().readText().trim()
        process.waitFor()
        if (looksLikeMac(out)) out.uppercase() else ""
    }.getOrDefault("")

    /** 像不像一个真实 MAC。空值、全零、`02:00:00:00:00:00` 都不算。 */
    private fun looksLikeMac(value: String): Boolean {
        val v = value.trim()
        if (!v.matches(Regex("[0-9A-Fa-f]{2}(:[0-9A-Fa-f]{2}){5}"))) return false
        return !v.equals("02:00:00:00:00:00", ignoreCase = true)
    }

    /**
     * 开 **WiFi 终端**通道。
     *
     * 和文件传输分开一个端口：传大文件会同时开几十条连接，都在一个 accept
     * 队列里排队的话，终端敲一个字符要等它们让路。
     */
    /** 停掉终端通道。 */
    private fun stopWifiTerminal() {
        if (wifiTerminalHandle == 0L) return
        BshNative.nativeWifiTerminalStop(wifiTerminalHandle)
        // ★ 借来的句柄**不能 free** ✗（第 120 轮修）——它归文件通道 ✓
        if (!wifiTerminalBorrowed) BshNative.nativeServerFree(wifiTerminalHandle)
        wifiTerminalHandle = 0L
        wifiTerminalBorrowed = false
        ServerService.appendLog("终端通道已关闭")
    }

    private fun startWifiTerminal(port: Int) {
        if (wifiTerminalHandle != 0L) {
            ServerService.appendLog("终端通道已经在跑（端口 ${wifiTerminalPort()}）")
            return
        }
        // ★★ 复用文件通道的句柄 —— 这一条是「Shizuku / rish 在 WiFi 下全废」的根因 ★★
        //
        // 原来这里另起一个 `nativeServerNew()` ✗ —— 那个 runtime 是**全新**的，
        // 设置全是默认值：token / as_root / su 路径 / cwd / **rish 路径**一个都没带 ✗。
        // 于是**终端通道**（正是终端会话走的那条 ✗）永远没有 Shizuku 能力 ✓，
        // 而文件通道有 ✓ —— 用户 2026-10-05 实测到的两个症状都由它解释：
        //   1. 客户端选 Shizuku 身份连 WiFi → 执行端日志
        //      「asked to run as shizuku but the server has no such capability」✗
        //   2. 普通身份下敲 `rish` → `/bin/sh: rish: inaccessible or not found`✗
        //      （`spawn_on_pty` 往 PATH 里加 rish 目录那一步，依赖的正是这份设置 ✗）
        //
        // 两个监听器本来就是「同一个开关下的两条通道」✓ 共用一份 runtime 才对 ✓
        // （`nativeWifiStart` 里已经把 token/身份/cwd/rish 都写进 settings 了 ✓）
        val borrowed = wifiHandle != 0L
        val handle = if (borrowed) wifiHandle else BshNative.nativeServerNew()
        if (!borrowed) {
            BshNative.nativeServerSetLog(handle, logFilePath())
            // 借来的句柄在 startWifi 里已经配过了，别重复配（也没坏处）。
            configureSessions(handle)
        }
        val actual = BshNative.nativeWifiTerminalStart(handle, port)
        if (actual <= 0) {
            ServerService.appendLog("终端通道开启失败（端口 $port，可能被占用）")
            if (!borrowed) BshNative.nativeServerFree(handle)
            return
        }
        wifiTerminalBorrowed = borrowed
        wifiTerminalHandle = handle
        publishNetInfo(wifiPort(), actual)
        ServerService.appendLog("终端通道已开启，端口 $actual")
    }

    /** 本机所有对外的 IPv4 地址（WiFi、热点、USB 网卡都算）。 */
    private fun localIpv4List(): List<String> = try {
        java.net.NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { it.inetAddresses.toList() }
            .filterIsInstance<java.net.Inet4Address>()
            .filter { !it.isLoopbackAddress }
            .mapNotNull { it.hostAddress }
            .distinct()
    } catch (_: Exception) {
        emptyList()
    }

    private fun stopWifi() {
        if (wifiHandle == 0L) return
        // ★ 先停终端通道（第 120 轮修）：它**借**的就是这个句柄 ✓
        // 反过来（先 free 再 stop）等于拿一个已经释放的指针去停监听器 ✗
        stopWifiTerminal()
        BshNative.nativeWifiStop(wifiHandle)
        BshNative.nativeServerFree(wifiHandle)
        wifiHandle = 0L
        publishNetInfo(wifiPort(), wifiTerminalPort())
        ServerService.appendLog("WiFi 通道已关闭")
    }



    override fun onDestroy() {
        stopEverything()
        // 服务真的没了：界面立刻能看到状态变化（见 companion 里 isRunning 那段注释）
        isRunning = false
        super.onDestroy()
    }

    private fun stopEverything() {
        running.set(false)
        stopWifi()
        // ★ 服务**真的**停了：把保活会话一并结束。
        //
        // 为什么这里和「链路断开」不一样：链路断了只是**脱附**（会话照跑，
        // 重连就附得回去）；服务停了则连重连的入口都没了（监听器全关、
        // 唤醒锁释放、通知撤掉），留着 root 会话在后台跑既找不回来也说不清。
        // 用户明确要的「手动清理」在这里落地。
        val killed = runCatching { BshNative.nativeSessionsKillAll() }.getOrDefault(0)
        if (killed > 0) {
            ServerService.appendLog("服务停止：已结束 $killed 个保活会话")
        }
        prefs().edit().putBoolean(KEY_ENABLED, false).apply()
        runCatching { serverSocket?.close() }
        serverSocket = null
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
        ServerService.appendLog("服务已停止")
    }

    // -----------------------------------------------------------------------
    // adb 控制
    //
    // 无头设备（电视盒子 / 车机 / 开发板）重启之后没人能去点界面，全靠这两条。
    // 只带 `--es/--ei` 参数，不需要界面参与。
    // -----------------------------------------------------------------------

    /**
     * 从 Intent 里读配置写进偏好。
     *
     * **只改传进来的那些字段**：没传的保持原样。全量覆盖的话，
     * `--es token x` 一条命令就会把工作目录、模式全冲成默认值。
     */
    private fun applyConfigFromIntent(intent: Intent) {
        val edit = prefs().edit()
        var changed = mutableListOf<String>()

        intent.getStringExtra("token")?.let {
            edit.putString(KEY_TOKEN, it)
            changed.add("token=${if (it.isEmpty()) "(空)" else "${it.length} 位"}")
        }
        intent.getStringExtra("cwd")?.let {
            edit.putString(KEY_CWD, it)
            changed.add("cwd=$it")
        }
        if (intent.hasExtra("mode")) {
            val m = intent.getIntExtra("mode", 0)
            edit.putInt(KEY_MODE, m)
            changed.add("mode=$m")
        }
        if (intent.hasExtra("as_root")) {
            val r = intent.getIntExtra("as_root", 0) != 0
            edit.putBoolean(KEY_AS_ROOT, r)
            changed.add("as_root=$r")
        }
        intent.getStringExtra("su_path")?.let {
            edit.putString(KEY_SU_PATH, it)
            changed.add("su_path=$it")
        }
        // Shizuku 开关也能用 adb 设：无头设备上点不到那个勾。
        if (intent.hasExtra("use_shizuku")) {
            val on = intent.getIntExtra("use_shizuku", 0) != 0
            edit.putBoolean(KEY_USE_SHIZUKU, on)
            changed.add("use_shizuku=$on")
        }
        if (intent.hasExtra("allow_unpaired")) {
            val a = intent.getIntExtra("allow_unpaired", 1) != 0
            edit.putBoolean(KEY_ALLOW_UNPAIRED, a)
            changed.add("allow_unpaired=$a")
        }
        // 保活会话的两个开关也能用 adb 设：无头设备上点不到那两个勾。
        if (intent.hasExtra("session_keepalive")) {
            val on = intent.getIntExtra("session_keepalive", 1) != 0
            edit.putBoolean(KEY_SESSION_KEEPALIVE, on)
            changed.add("session_keepalive=$on")
        }
        if (intent.hasExtra("no_keepalive_privileged")) {
            val on = intent.getIntExtra("no_keepalive_privileged", 0) != 0
            edit.putBoolean(KEY_NO_KEEPALIVE_PRIVILEGED, on)
            changed.add("no_keepalive_privileged=$on")
        }
        if (intent.hasExtra("session_ring_bytes")) {
            // 负数和 0 一样表示「用执行核默认值」，别写进去一个非法的负数。
            val n = intent.getIntExtra("session_ring_bytes", 0).coerceAtLeast(0)
            edit.putInt(KEY_SESSION_RING_BYTES, n)
            changed.add("session_ring_bytes=$n")
        }
        edit.apply()

        // ★ 保活开关是**每次起会话时**读的，但进程级那张表要立刻知道变化
        //   （「特权会话不保活」在链路断开时才用得上）。这里马上重灌一遍，
        //   不用等下一次 start。
        if (intent.hasExtra("session_keepalive") ||
            intent.hasExtra("no_keepalive_privileged") ||
            intent.hasExtra("session_ring_bytes")
        ) {
            runCatching { configureSessions() }
                .onFailure { appendLog("保活开关下发失败：${it.message}") }
        }

        // 配置是**每次连接时**重新读的，所以不用重启服务；但蓝牙监听器
        // 的名字 / 是否允许未配对是在 accept 时决定的，改了要重来才生效。
        appendLog(
            if (changed.isEmpty()) "adb 配置：没有可改的字段"
            else "adb 配置：${changed.joinToString(", ")}（下次连接生效）"
        )
    }

    /** 打一行机器可读的状态，脚本 `grep BSH_STATUS` 就能拿到。 */
    private fun reportStatus() {
        val p = prefs()
        val wifiPort = wifiPort()
        val sessions = BshNative.parseSessions(BshNative.nativeSessionsSummary())
        appendLog(
            "$STATUS_TAG running=${if (running.get()) 1 else 0}" +
                " bt=${if (serverSocket != null) 1 else 0}" +
                " wifi_port=$wifiPort" +
                " wifi_clients=${if (wifiPort > 0) wifiConnections() else 0}" +
                " token_len=${(p.getString(KEY_TOKEN, "") ?: "").length}" +
                " mode=${p.getInt(KEY_MODE, 0)}" +
                " as_root=${if (p.getBoolean(KEY_AS_ROOT, false)) 1 else 0}" +
                " cwd=${p.getString(KEY_CWD, "")}" +
                // 存活会话数直接进主状态行：脚本一条 grep 就能同时看到
                // 「服务在不在」和「还有几条会话活着」。
                " sessions=${sessions.count}" +
                " sessions_attached=${sessions.attached}" +
                " session_boot=${sessions.boot}" +
                " keepalive=${if (sessions.keepalive) 1 else 0}" +
                " core=${BshNative.nativeServerVersion()}"
        )
        // 每会话的占用单独几行，见 reportSessions。
        reportSessions()
        // Shizuku 单独一行：它是个可选能力，混在状态行里会让人以为必须有。
        appendLog(ShizukuShell.describe())
    }

    private fun prefs() = getSharedPreferences(PREFS, MODE_PRIVATE)

    // -----------------------------------------------------------------------
    // 蓝牙监听
    // -----------------------------------------------------------------------

    private fun acceptLoop() {
        val adapter = BluetoothAdapter.getDefaultAdapter()
        if (adapter == null) {
            ServerService.appendLog("这台设备没有蓝牙适配器，无法作为执行端")
            return
        }
        if (!adapter.isEnabled) {
            ServerService.appendLog("蓝牙没打开，请在系统设置里打开蓝牙")
            return
        }

        while (running.get()) {
            // 无头设备的关键：**用不安全通道监听**。
            //
            // RFCOMM 的「安全」指的是 L2CAP 层要求链路已认证/加密，也就是
            // 必须配对。不安全通道没有这个要求，所以对端**不需要配对**就能连上，
            // 系统那个必须有人点「确认」的配对框根本不会出现。
            //
            // 代价是这一跳没有蓝牙层的加密和身份认证。所以协议里**始终有 token
            // 校验**兜底（见 ServerConfig::token）——没有正确 token 连上也执行不了
            // 任何命令。要更强的话可以把开关关掉，回退成必须配对。
            val allowUnpaired = prefs().getBoolean(KEY_ALLOW_UNPAIRED, true)
            val socket = try {
                if (allowUnpaired) {
                    adapter.listenUsingInsecureRfcommWithServiceRecord(SERVICE_NAME, SPP_UUID)
                } else {
                    adapter.listenUsingRfcommWithServiceRecord(SERVICE_NAME, SPP_UUID)
                }
            } catch (e: SecurityException) {
                ServerService.appendLog("缺少 BLUETOOTH_CONNECT 权限：${e.message}")
                return
            } catch (e: IOException) {
                ServerService.appendLog("注册 SDP 记录失败：${e.message}")
                Thread.sleep(2000)
                continue
            }
            serverSocket = socket
            ServerService.appendLog(
                "正在监听（服务名 \"$SERVICE_NAME\"，UUID $SPP_UUID，" +
                    if (allowUnpaired) "允许未配对接入）" else "需已配对）"
            )

            while (running.get()) {
                val client = try {
                    socket.accept()
                } catch (e: IOException) {
                    // 正常停止时 close() 也会让 accept 抛异常，这里不当作错误。
                    if (running.get()) {
                        ServerService.appendLog("accept 失败：${e.message}")
                        Thread.sleep(500)
                    }
                    break
                }
                ServerService.appendLog("客户端接入：${client.remoteDevice?.address ?: "未知"}")
                thread(name = "bsh-session") { handleConnection(client) }
            }

            runCatching { socket.close() }
            serverSocket = null
        }
    }

    /**
     * 会话结束时把**原因**记清楚。
     *
     * 以前只在「服务端主动结束」那条分支里写了一句笼统的「会话结束」，而
     * 鉴权失败时服务端是**直接关连接**的——客户端读到 EOF 就走了另一条路，
     * 于是用户只看到「客户端接入」，完全不知道是自己 token 填错了。
     */
    private fun reportSessionEnd(handle: Long) {
        val st = BshNative.parseStats(BshNative.nativeServerStats(handle))
        if (st != null && !st.authenticated) {
            ServerService.appendLog("鉴权失败：token 不匹配，已拒绝这次连接")
        } else {
            ServerService.appendLog("会话结束（客户端断开或发了 BYE）")
        }
    }

    /**
     * 处理一条连接。
     *
     * 两个线程：读线程把蓝牙收到的字节喂给 Rust；写线程把 Rust 要发的字节写回蓝牙。
     * 必须是两个——`read()` 是阻塞的，如果串行做，命令的输出要等到客户端下一次
     * 发数据才会被推出去。
     */
    private fun handleConnection(client: BluetoothSocket) {
        val handle = BshNative.nativeServerNew()
        val writerDone = AtomicBoolean(false)

        try {
            val p = prefs()
            val token = p.getString(KEY_TOKEN, "").orEmpty()
            val asRoot = p.getBoolean(KEY_AS_ROOT, false)
            val suPath = p.getString(KEY_SU_PATH, "").orEmpty()
            val mode = p.getInt(KEY_MODE, 0)
            val cwd = p.getString(KEY_CWD, "").orEmpty()
            // **能力声明，不是开关。**
            //
            // 只要 Shizuku 授权了、rish 也在，就把路径报给 Rust——服务端只负责
            // 「有没有这个能力」。用不用由客户端在 HELLO 里点名（Elevate）。
            // 以前这里看的是一个「用 Shizuku 执行」的勾，方向反了。
            val rishPath = if (ShizukuShell.hasPermission()) {
                ShizukuShell.rishPath(this).orEmpty()
            } else {
                ""
            }

            // 顺序无所谓：setLog 运行中调用也不会报错，只影响下一次 start。
            BshNative.nativeServerSetLog(handle, logFilePath())
            // ★ 每条蓝牙连接都是**新句柄**，所以会话目录要再灌一次。
            //   表本身是**进程级**的（上面那个 nativeSessionsConfigure），
            //   所以蓝牙这条连接和 8900 那条链路看到的是同一批会话——
            //   这正是「两条通道共用一张表」的落点。
            configureSessions(handle)

            val rc = BshNative.nativeServerStart(
                // useShizuku 那个参数已经没意义了（身份由客户端点名），
                // 传 false 占位；JNI 签名暂时不动，免得两边一起改。
                handle, token, asRoot, suPath, mode, cwd, false, rishPath,
            )
            if (rc != 0) {
                ServerService.appendLog("启动会话失败（返回 $rc）")
                return
            }

            val input = client.inputStream
            val output = client.outputStream

            val writer = thread(name = "bsh-writer") {
                try {
                    while (!writerDone.get()) {
                        val pending = BshNative.nativeServerOutLen(handle)
                        if (pending > 0) {
                            val bytes = BshNative.nativeServerTakeOut(handle)
                            if (bytes.isNotEmpty()) {
                                output.write(bytes)
                                output.flush()
                            }
                            continue
                        }
                        if (BshNative.nativeServerStatus(handle) == BshNative.STATUS_FINISHED) break
                        Thread.sleep(WRITER_POLL_MS)
                    }
                    // 收尾：把最后一批输出写完再走。
                    val tail = BshNative.nativeServerTakeOut(handle)
                    if (tail.isNotEmpty()) {
                        output.write(tail)
                        output.flush()
                    }
                } catch (e: IOException) {
                    ServerService.appendLog("写回蓝牙失败：${e.message}")
                }
            }

            // **看门狗：会话结束了要有人把读循环叫醒。**
            //
            // 服务端拒绝鉴权之后只是自己结束会话，**不会关蓝牙 socket**
            // （RFCOMM 那头还开着），而 `BluetoothSocket` 又没有读超时接口，
            // `read()` 就永远阻塞。结果那句「鉴权失败」永远打不出来，
            // 用户看到的只有「客户端接入」然后一片安静。
            val endReported = AtomicBoolean(false)
            // 这一端**自己**关掉的连接，不算"读取中断"。
            //
            // 服务端拒绝鉴权之后不会关蓝牙 socket，看门狗得主动 close 才能把
            // 阻塞在 read() 上的主循环叫醒。那个 close 会让 read 抛 IOException，
            // 不区分的话用户会先看到「鉴权失败」、紧接着又看到一句莫名其妙的
            // 「读取中断：Socket closed」，像是出了两个问题。
            val closedByUs = AtomicBoolean(false)
            val watchdog = thread(name = "bsh-watch") {
                while (!writerDone.get()) {
                    if (BshNative.nativeServerStatus(handle) == BshNative.STATUS_FINISHED) {
                        if (endReported.compareAndSet(false, true)) {
                            reportSessionEnd(handle)
                        }
                        // 关掉 socket，让阻塞中的 read() 返回，主循环才能收尾。
                        closedByUs.set(true)
                        runCatching { client.close() }
                        return@thread
                    }
                    Thread.sleep(SESSION_POLL_MS)
                }
            }

            val buffer = ByteArray(8 * 1024)
            try {
                while (running.get()) {
                    val n = input.read(buffer)
                    if (n < 0) {
                        // 对端关了连接。**这里也要说清楚为什么结束**——
                        // 服务端拒绝鉴权之后会直接关连接，客户端读到的就是 EOF。
                        if (endReported.compareAndSet(false, true)) {
                            reportSessionEnd(handle)
                        }
                        break
                    }
                    if (n > 0) {
                        BshNative.nativeServerFeed(handle, buffer.copyOf(n))
                    }
                    if (BshNative.nativeServerStatus(handle) == BshNative.STATUS_FINISHED) {
                        if (endReported.compareAndSet(false, true)) {
                            reportSessionEnd(handle)
                        }
                        break
                    }
                }
            } catch (e: IOException) {
                // 见 closedByUs 的说明：自己关的连接不出现在日志里。
                if (!closedByUs.get()) {
                    ServerService.appendLog("读取中断：${e.message}")
                }
            }

            // 告诉 Rust 对端没了。
            //
            // ★ v2 语义变了：以前这一句会让 `serve()` 收尾时**杀掉还在跑的
            //   子进程**；保活打开之后它只是**脱附**——会话（解释器、前台作业、
            //   输出落盘）继续在执行端跑，客户端重连时 `SESSION_ATTACH` 附回去
            //   并补齐断线期间的输出。真的结束只有 `SESSION_KILL` 一条路。
            //   （v1 的执行核上这条路没变，仍是断开即收尾；见真机实验报告。）
            BshNative.nativeServerFeedEof(handle)
            Thread.sleep(60)
            writerDone.set(true)
            writer.join(1500)

            BshNative.parseStats(BshNative.nativeServerStats(handle))?.let {
                ServerService.appendLog(
                    "本次会话：${it.commands} 条命令，拒绝 ${it.denied} 条，发出 ${it.bytesOut} 字节"
                )
            }
        } catch (e: SecurityException) {
            ServerService.appendLog("权限不足：${e.message}")
        } catch (e: Throwable) {
            ServerService.appendLog("会话异常：${e.message}")
        } finally {
            writerDone.set(true)
            BshNative.nativeServerClose(handle)
            runCatching { client.close() }
            // ★ 链路真的断了：按开关决定要不要顺手清掉特权会话。
            //
            // 这是安卓侧**唯一**确实知道「对端走了」的时刻（WiFi 那两条通道的
            // 连接生命周期在执行核里，Kotlin 这边没有回调）。
            //
            // 注意分工：**新建的**特权会话由执行核拦在建表之前
            // （`ServerConfig::no_keepalive_privileged`），三条通道都精确生效；
            // 这里清的是**开关被打开之前就已经在表里**的那些。
            // 返回 -1 = 开关没开，什么都没动。
            val swept = runCatching { BshNative.nativeSessionsLinkClosed("android-bluetooth") }
                .getOrDefault(-1)
            if (swept > 0) {
                ServerService.appendLog("特权会话不保活：随链路清掉了 $swept 个")
            }
            // 报一次链路断开之后的会话数——排查「断了之后到底还剩几条」
            // 全靠这一行，不用去猜。
            reportSessions()
            BshNative.nativeServerFree(handle)
        }
    }

    private fun logFilePath(): String =
        java.io.File(filesDir, "bsh-server.log").absolutePath

    // -----------------------------------------------------------------------
    // 保活会话（v2）
    //
    // 会话活在**执行端**而不是连接上：断开 = 脱附（会话照跑），
    // 重连 = 附回去并补齐断线期间的输出。这一层只负责三件事：
    //   1. 把开关和目录灌进执行核（[configureSessions]）
    //   2. 把「存活会话数 + 每会话占用」打进 STATUS 上报（[reportSessions]）
    //   3. 提供**手动**清理的出口（[ACTION_SESSIONS_KILL]）
    // -----------------------------------------------------------------------

    /**
     * 保活会话的目录（**父**目录，执行核会在它下面建 `sessions/`）。
     *
     * 用 App 的**私有**目录而不是 `/sdcard`：
     *
     * * 会话日志里是原始终端输出，可能有密钥、token、路径 —— 私有目录默认
     *   只有本 App 能读（root 和 adb 当然还是读得到，那是用户自己的机器）。
     * * 放外部存储的话，卸载 App 不会删干净；而这里**恰恰**要求
     *   「保留不上限」，卸载时跟着清掉才是对的。
     *
     * `logFilePath()`（`bsh-server.log`）也在这个目录下，两者并排，
     * 真机上 `su -c ls /data/data/com.bshell.server/files/` 一眼都能看到。
     */
    private fun sessionsDir(): String = filesDir.absolutePath

    /** `1` / `0`，给日志用（别在日志里写 true/false，脚本要 grep）。 */
    private fun onOff(on: Boolean): String = if (on) "开" else "关"

    /**
     * 把「会话保活」的两个开关和会话目录灌进执行核，并让 [handle] 用共享的表。
     *
     * **每一条通道起监听/接连接之前都要调**：执行核那边每次建运行时都会
     * 自己造一张会话表，不显式指定的话，蓝牙开的会话 8900 那条链路就看不见。
     * 表本身挂在**进程**上，所以重复调用只有第一次真的建表（返回 1），
     * 之后只是更新两个开关——服务 stop/start 不会把会话表重建掉。
     *
     * @param handle 传 0 表示只配进程级的表，不碰具体句柄。
     */
    private fun configureSessions(handle: Long = 0L) {
        val p = prefs()
        val keepalive = p.getBoolean(KEY_SESSION_KEEPALIVE, true)
        val noPriv = p.getBoolean(KEY_NO_KEEPALIVE_PRIVILEGED, false)
        val ring = p.getInt(KEY_SESSION_RING_BYTES, 0)

        val created = BshNative.nativeSessionsConfigure(
            sessionsDir(), keepalive, noPriv, logFilePath(),
        )
        if (created == 1) {
            appendLog(
                "保活会话表已建立：${sessionsDir()}/sessions" +
                    "（会话保活=${onOff(keepalive)}，" +
                    "特权会话保活=${onOff(!noPriv)}，" +
                    "ring 上限=${if (ring <= 0) "默认 512 KiB" else "$ring 字节"}；" +
                    "会话数量与日志大小均不设上限）"
            )
        }
        if (handle != 0L) {
            BshNative.nativeServerSetSessions(handle, sessionsDir(), ring)
        }
    }

    /**
     * 把「存活会话数 + 每会话占用」报出去。
     *
     * 汇总一行 [SESSIONS_TAG]，每个会话一行 [SESSION_TAG]——脚本按前缀 grep。
     * 每行里的 `log_bytes` / `ring_bytes` / `attached` 就是客户端要显示的三项；
     * 「不上限」意味着**清理与否由用户判断**，所以这三个数必须如实报出来。
     */
    private fun reportSessions() {
        val s = BshNative.parseSessions(BshNative.nativeSessionsSummary())
        appendLog(
            "$SESSIONS_TAG boot=${s.boot} count=${s.count} state=${s.state}" +
                " log_bytes=${s.logBytes} ring_bytes=${s.ringBytes} attached=${s.attached}" +
                " keepalive=${if (s.keepalive) 1 else 0}" +
                " priv_keepalive=${if (s.noKeepalivePrivileged) 0 else 1}" +
                " dir=${s.dir}"
        )
        for (line in BshNative.nativeSessionsLines().split('\n')) {
            if (line.isNotBlank()) appendLog("$SESSION_TAG $line")
        }
        // ★ 表是空的**必须说清是哪一种空**，不能只丢一个 0 出去。
        //
        // 客户端手上有会话 id、这边却一条都没有时，只有两种可能：
        //   * boot 和上次一样  ⇒ 会话真的结束了（被结束 / 解释器退出）
        //   * boot 变了        ⇒ 执行端重启过（前台服务被回收、App 被更新）
        // 两种都**不做任何自动恢复**——那会造假。如实说「没了」，
        // 让客户端把它标成已失效，而不是反复重试附着（那只会一直失败）。
        if (s.state == BshNative.SESSION_STATE_LOST) {
            appendLog(
                "$SESSIONS_TAG 没有存活会话（boot=${s.boot}）。" +
                    "客户端若还记着会话 id：boot 没变 = 会话已结束；" +
                    "boot 变了 = 执行端重启过。两种情况都不会自动恢复，" +
                    "请把本地那条标成「已失效」，不要重试附着。"
            )
        }
    }

    // -----------------------------------------------------------------------
    // 前台服务 + 唤醒锁
    // -----------------------------------------------------------------------

    private fun createNotificationChannel() {
        val channel = NotificationChannel(
            CHANNEL_ID,
            getString(R.string.notif_channel),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = getString(R.string.notif_channel_desc)
            setShowBadge(false)
        }
        getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
    }

    private fun buildNotification(): Notification {
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this,
            1,
            Intent(this, ServerService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.notif_title))
            .setContentText(getString(R.string.notif_text))
            .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
            .setOngoing(true)
            .setContentIntent(open)
            .addAction(
                Notification.Action.Builder(
                    null,
                    getString(R.string.notif_stop),
                    stop,
                ).build()
            )
            .build()
    }

    private fun acquireWakeLock() {
        if (wakeLock?.isHeld == true) return
        val pm = getSystemService(PowerManager::class.java)
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "bsh-server:listen").apply {
            setReferenceCounted(false)
            acquire()
        }
    }
}
