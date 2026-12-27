package com.bshell.sender.miuix.session

import android.bluetooth.BluetoothManager
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.bshell.sender.BluetoothTransport
import com.bshell.sender.FallbackTransport
import com.bshell.sender.R
import com.bshell.sender.ShellLink
import com.bshell.sender.ShellTransport
import com.bshell.sender.TcpTransport
import com.bshell.sender.miuix.term.MiuixTerminal

/**
 * 用户选的链路。语义与原版三选一一致：
 *
 * * [AUTO] —— 填了 WiFi 地址就先试 WiFi，失败退蓝牙（`FallbackTransport`）；
 *   没填地址就直接蓝牙
 * * [BT_ONLY] —— 只用蓝牙
 * * [WIFI_ONLY] —— 只用 WiFi；**地址为空时明确报错，不偷偷退回蓝牙**
 *   （用户会以为自己走的是 WiFi —— 原版对此有专门注释，是刻意行为）
 */
enum class TransportChoice { AUTO, BT_ONLY, WIFI_ONLY }

/** The request currently being prepared or sent to the remote shell. */
data class CodexStartRequest(
    val projectDirectory: String,
    val dangerouslyBypass: Boolean,
)

/** Result of the most recent explicit Codex launch attempt. */
sealed class CodexStartResult {
    data class Started(val command: String) : CodexStartResult()
    data class Failed(val message: String) : CodexStartResult()
}


/**
 * -m 版（Compose）的会话控制器。
 *
 * 原版的这套逻辑写在 3810 行的 `MainActivity` 里，和 View/XML 的界面代码缠在一起。
 * 这里把它抽成**不依赖任何 View 的普通类**，这样它能被任意界面驱动 ——
 * 阶段 1 先给终端页用，阶段 2 的连接设置页直接复用同一个实例。
 *
 * **它只做三件事**：发起连接、把远端字节喂给终端、把用户的输入送出去。
 * 界面状态用 Compose 的 `mutableStateOf` 暴露，UI 直接读，不需要额外的事件总线。
 *
 * ---------------------------------------------------------------------------
 * 三条从原版继承下来的铁律（都有实测故障背书，别改）：
 *
 * 1. **回调全部来自读取线程**（`ShellLink` 的 run 循环里），所以这里统一
 *    `post {}` 回主线程再动状态和终端 —— 直接碰 View 会崩。
 * 2. **握手完成前不许发任何非 HELLO 消息**。看尺寸、看命令的入口一律判 `grantedMode`，
 *    服务端握手前只认 HELLO，别的直接断且**连日志都不留**。
 * 3. **exec 模式下绝不能往终端发 STDIN / RESIZE**：服务端会回
 *    「no running command with that id」/「unexpected RESIZE message」，
 *    点几下屏幕就被错误刷满（看起来像「漏字」）。
 * ---------------------------------------------------------------------------
 */
class TerminalSession(private val appContext: Context) : ShellLink.Listener {

    // ---- 界面直接读的状态 ----
    /** 状态行文字（单行三段：连接状态；终端/命令；服务端版本）。 */
    var statusText by mutableStateOf("")
        private set

    /**
     * 让**界面层**写一句状态（比如连接页拦下"token 是空的"那种前置提醒 ✓）。
     *
     * 不直接把 `statusText` 放开写：状态行是会话自己的门面，随口就能改会让人分不清
     * 哪句是"真的连过了"哪句是"界面在唠叨" ✗ —— 留一个明确命名的方法 ✓
     */
    fun note(message: String) {
        statusText = message
    }

    /**
     * 往终端里写**一条本地提示**（不是远端输出 ✓ 2026-10-06 加 ✓）。
     *
     * 为什么需要它 ✗：像"原来那条会话回不去了，已经落到 xxxx"这种话，
     * 只写在覆盖层的状态区里，**人在终端页时看不见** ✗ ——
     * 而那正是用户觉得自己"历史没了"的时刻 ✓ 必须在他眼前的屏幕上说一句 ✓。
     *
     * 与远端无关 ✓：走的是本地注入那条路（[appendLocal] ✓ 视图还没挂上就先攒着 ✓），
     * 一个字节都不会发给执行端 ✓。
     */
    fun localNotice(text: String) {
        appendLocal(text)
    }

    /** 是否已握手。注意它是**服务端授予之后**才算真，不能用「点了连接」代替。 */
    var connected by mutableStateOf(false)
        private set

    /** 当前链路标签，例如 `tcp 192.168.10.7:8900`。 */
    var linkLabel by mutableStateOf("")
        private set

    /** 服务端**实际授予**的模式。它同时决定 3 件事：能不能发 STDIN、能不能发 RESIZE、要不要本地回显。 */
    var grantedMode by mutableIntStateOf(MODE_EXEC)
        private set

    /** 最近一次握手的全文（会话信息用）。 */
    var sessionInfo by mutableStateOf("")
        private set

    /** 远端是否开着鼠标上报（决定「鼠标」那颗键的字样）。 */
    var mouseReporting by mutableStateOf(false)
        private set

    /** Explicit Codex launch state consumed by the terminal page and launch panel. */
    var codexStartRequest by mutableStateOf<CodexStartRequest?>(null)
        private set

    var codexStartResult by mutableStateOf<CodexStartResult?>(null)
        private set

    var codexStarting by mutableStateOf(false)
        private set

    /** The interpreter reported by the most recent handshake, such as cmd.exe or /bin/sh. */
    var remoteShell by mutableStateOf("")
        private set

    // ---- 由界面注入 ----
    /** 终端视图。界面在 `AndroidView(factory=)` 里赋值。 */
    /**
     * 终端视图。
     *
     * **setter 里要补发缓存** ✗ —— 这是用户反馈"连上后终端一片空白"（第 7 条）的根因 ✓
     *
     * 链路：用户在①连接页点「连接」→ 握手成功、服务端立刻推横幅和第一个提示符 →
     * 但 `HorizontalPager` **只组合当前页** ✗ 所以此时②终端页**还没有 TerminalView** ✓
     * → `onOutput` 里 `terminal?.feed()` 把这些字节**默默扔了** ✗
     * → 等用户切到终端页，看到的是一片黑 ✓（实测就是如此）
     *
     * 所以：视图没挂上时先攒着，挂上时一股脑喂给它 ✓
     */
    var terminal: MiuixTerminal? = null
        set(value) {
            field = value
            if (value != null) {
                val pending = pendingOut
                pendingOut = null
                if (pending != null && pending.isNotEmpty()) value.appendRemoteBytes(pending)
                // exec 模式下攒着的那句话（横幅/摘要）：视图没挂上时没有地方可写 ✗
                pendingLocalText?.let { text ->
                    pendingLocalText = null
                    appendLocal(text)
                }
                // 视图挂上来了、而且已经有真实尺寸 → 立刻把尺寸补给服务端，
                // 顺带把等着的横幅打出去（见 onHandshake 里那段注释）。
                if (connected && grantedMode == MODE_SHELL && value.hasRealSize()) {
                    sendResize(value.terminalCols(), value.terminalRows(), immediate = true)
                } else if (pendingBanner != null) {
                    // 挂上来的时候还没量过尺寸（factory 阶段宽高都是 0）→ 等布局完再补一次。
                    // 这一句是**兜底**：正常情况下 `onSizeChanged` 会触发 `onResize`，
                    // 尺寸由那条路报上去；但万一视图的真实尺寸恰好就是默认的 80x24，
                    // 那条路不会触发，横幅就永远打不出来 ✗
                    value.post {
                        if (connected && grantedMode == MODE_SHELL && value.hasRealSize()) {
                            sendResize(value.terminalCols(), value.terminalRows(), immediate = true)
                        }
                    }
                }
            }
        }

    /** 视图还没挂上时收到的输出。限长防止"长时间停在别的页"时无限增长 ✓ */
    private var pendingOut: ByteArray? = null

    /** 视图还没挂上时要说的话（exec 模式的横幅摘要），挂上后原样写进去 ✓ */
    private var pendingLocalText: String? = null

    /**
     * **等尺寸确定之后再打**的横幅（shell 模式）。
     *
     * 为什么不能握手完就打：横幅是让**远端自己 echo** 的，而远端的折行宽度就是
     * PTY 宽度 ✗。用户在连接页点「连接」时终端页还没组合 → 视图是 null →
     * HELLO 只能带兜底尺寸 80x24 → 服务端按 80 列建 PTY → 横幅按 80 列折行，
     * 本地却按 56 列画 → 行首错位、左边像是被切掉半截（实测就是这个现象 ✓）。
     * 所以：先等视图报上真实尺寸、把 RESIZE 发出去，再让远端打横幅 ✓
     */
    private var pendingBanner: String? = null

    /** 往状态栏之外再冒一句话（原版的 toast）。 */
    var onSystemMessage: ((String) -> Unit)? = null

    /**
     * **每次握手成功**都回调一次（含自动重连 ✓）。★ 2026-10-06 加的（会话/历史功能）
     *
     * 为什么需要它 ✗：这一刻是唯一的"新仿真器刚建好"的时刻 ✓ —— 上面那句
     * `terminal?.resetEmulator()` 刚把屏幕清空 ✓，"本地已知的输出序号"全部作废 ✓。
     * `SessionCenter` 就是在这里决定"要不要自动附回上次那个会话" ✓
     * （设置页可以关 ✓ 默认开 ✓）。
     *
     * 回调在**主线程**上（整个 onHandshake 都在 main.post 里 ✓）——
     * 别在这里做耗时的事 ✗（发一条协议消息可以 ✓ 它只是排进 outbox ✓）。
     */
    var onHandshakeDone: (() -> Unit)? = null


    // -----------------------------------------------------------------------
    // 会话保活（协议 v2）：ShellLink.Listener 那三个回调的转发
    //
    // 为什么要有这一层 ✗：`ShellLink` **只有一个** listener ✗（就是本类 ✓），
    // 会话事件也只能从这里转出去 ✓ —— 和 [onBtList] / [onBtCopy] 一个套路 ✓。
    // 转发**不切线程** ✗（和 `onFileData` 那条路一样 ✓）：`ShellLinkSessionApi`
    // 内部自己 `main.post` ✓，这里再切一次纯属白绕一圈 ✓。
    // ⚠️ 四个都是**单槽** ✓（今天只有 `ShellLinkSessionApi` 用 ✓）。
    // -----------------------------------------------------------------------

    /** `KIND_SESSION_INFO`（会话列表应答 / 单条会话 / `SESSION_OK` 确认 ✓）。 */
    var onSessionInfoEvent: ((count: Int, text: String) -> Unit)? = null

    /** `KIND_SESSION_REPLAY`（回放与实时转发 ✓；`sessionId` 可能是**空串** ✓ 见 `SessionCenter` ✓）。 */
    var onSessionReplayEvent: ((sessionId: String, seqStart: Long, bytes: ByteArray) -> Unit)? = null

    /** `KIND_SESSION_GONE`（会话被杀 / 解释器退出 ✓）。 */
    var onSessionGoneEvent: ((sessionId: String) -> Unit)? = null

    /**
     * 保活连接上"**解释器结束了**"（真收到 `Exit` 事件 ✓）。
     *
     * 连接**留着**（见 [onRemoteShellExited] 里那块注释 ✓）—— 只把**本机记的那个会话**
     * 作废 ✓（`SessionCenter` 接这个回调 ✓）。不接的话本机记着一个已经没了的 id ✓
     * 下次重连又要白撞一次附回 ✗。
     */
    var onInterpreterExited: (() -> Unit)? = null

    /**
     * 一条会话命令**失败**了（由 [onFailure] 按 [sessionOpPending] 转过来 ✓）。
     *
     * `Failure` 事件里没有"这是哪条命令的失败" ✗ ⇒ 谁发起谁立 [sessionOpPending] ✓
     * （和 [copyPending] 一个套路 ✓）—— 不这么做的话，用户在覆盖层里点「附着」失败，
     * 只有终端页那行系统消息有记录 ✗ 而人正在覆盖层里，看不到 ✓。
     */
    var onSessionErrorEvent: ((message: String) -> Unit)? = null

    /**
     * **协议级错误 / 未授权失败**该不该算成"某条会话操作的失败" ✓ ——
     * 返回归属到的操作名，返回 null 表示**不认领** ✓。
     *
     * @param stage 诊断行里用的 stage 名（`protocol-error` / `failure-unauthorized` ✓）——
     *   由调用方给 ✓，因为只有它知道这条错误是从哪条通路来的 ✓。
     *
     * ★ 为什么需要它 ✗（2026-10-06 真机缺陷第十二、十三次 ✓）：执行端拒绝一次附着时，
     *   回来的错误走的是**两条不经过会话失败通路**的分支 ——
     *   * 协议级 `Message::Error` ⇒ [onProtocolError] ✓
     *   * `UNAUTHORIZED` ⇒ [onFailure] 里那个 `if`（以前到此就结束 ✓ 连 `else` 都进不去 ✓）
     *   两处都不接的话，会话侧那套在飞记账 / 失败归属 / 认领推进一个字节都跑不到 ✓
     *   ⇒ walk 只能干等超时 ✓（真机量到 2.503 秒一条 ✓）。
     *
     * 谁接：`ShellLinkSessionApi.claimProtocolError` ✓ —— 它按"有没有会话操作在飞"决定
     * 认不认领 ✓，并且**只对列表例外**（列表不带会话令牌 ⇒ 被拒只可能是连接级 ✓）。
     * 认领之后，那两条分支各自的原有处理都**不再执行** ✓。
     */
    var onProtocolErrorClaim: ((stage: String, message: String) -> String?)? = null

    /** 有没有"正在等一条会话命令的结果"（见 [onSessionErrorEvent] ✓）。 */
    @Volatile
    var sessionOpPending = false

    /**
     * 最近一次 `HelloOk` 摘要里执行端授予的**协议版本**（`version=` 字段 ✓；0 = 还不知道 ✓）。
     *
     * 界面用它判断"这台执行端支不支持会话保活（v2）" ✓ —— 见
     * `ShellLinkSessionApi.available` ✓。**不要写死**：执行端同时接受 v1 与 v2 客户端 ✓
     * （`bshell_proto::MIN_PROTOCOL_VERSION` = 1 ✓），把 v1 执行端当成"支持"会让
     * 在线会话那一块永远空着 ✓ 用户只会以为功能坏了 ✗。
     */
    var serverProtocolVersion: Int = 0
        private set

    /** 最近一次 `HelloOk` 摘要里有没有 `keepalive=1`（v2 能力的另一个判据 ✓）。 */
    var serverKeepAlive: Boolean = false
        private set

    /**
     * 这条连接是不是**保活会话**（协议 v2 + 执行端明确开了 keepalive ✓）。
     *
     * 它决定三件事（都是 2026-10-06 真机事故换来的 ✓）：
     *   1. 收到 `Exit` 时**不拆连接** ✓（见 [onRemoteShellExited] ✓）
     *   2. 不累计 [rapidExitCount]、不触发熔断 ✓
     *   3. 链路断开时同样不参与熔断 ✓（见 [onDisconnected] ✓）
     */
    fun keepAliveOn(): Boolean =
        grantedMode == MODE_SHELL &&
            serverProtocolVersion >= KEEPALIVE_PROTOCOL_VERSION &&
            serverKeepAlive

    private var link: ShellLink? = null
    private var lastCommandId = -1

    /**
     * 握手代数：每成功握手一次 +1 ✓（第 123 轮加 ✗ 见 [onExit]）
     *
     * 用来**认领**迟到的 `Exit` ✗：解释器死掉和"读到它的 Exit 帧"之间隔着一次
     * 主线程投递 ✓，这中间可能已经自动重连、新会话都握上手了 ✗ ——
     * 那条迟到的 Exit 再去写「远端 shell 已退出，正在重连…」，就会**插在新提示符后面** ✗
     * （用户 2026-10-05 报的"这句话没有单独换行"✓ 复现 6 次中 1 次 ✓ 就是它 ✓）
     * 带上代数一比对：不是当代的 Exit 直接丢掉 ✓ 屏幕上不会有半截错位 ✓
     */
    @Volatile
    private var handshakeGen = 0

    // 最近一次是怎么连上的 —— 自动重连必须**原样重来**：
    // 曾经有过「重连时判回蓝牙」的 bug，因为下拉框已经被同步到连上的那台设备，
    // 而用户实际连的是 IP（原版注释里专门记了这条）。
    private var lastChoice = TransportChoice.AUTO
    private var lastWifiHost = ""
    private var lastWifiPort = 8900
    private var lastBtAddress: String? = null
    private var lastBtName = ""
    private var lastToken = ""
    private var lastShellMode = true
    private var lastElevate = 0
    private var hasLastConnection = false

    // Codex may need a persistent PTY even when the current connection is exec.
    // Keep this state separate from the shell default preference. Launching
    // Codex must never silently change the user's next-connection default.
    private var codexCommand: String? = null
    private var codexReconnectForStart = false

    // 上一次**界面真实报上来**的行列（存盘）。连接页点「连接」时终端页还没组合，
    // 视图是 null —— 这时不能退回 80x24 去建 PTY ✗（远端按 80 折行、本地按 56 画，
    // 行首全错位）。用上次实测的尺寸，几乎总是对的；第一次装 App 才落到 80x24 ✓
    private var lastCols = prefs().getInt(KEY_LAST_COLS, 80)
    private var lastRows = prefs().getInt(KEY_LAST_ROWS, 24)

    // 远端 shell 死亡后的自动重连（原版的熔断参数，一个都不能少）
    private var connectedAtMs = 0L
    private var rapidExitCount = 0
    private var autoReconnecting = false

    private val main = Handler(Looper.getMainLooper())

    // -----------------------------------------------------------------------
    // 连接
    // -----------------------------------------------------------------------

    /**
     * 发起一次连接。
     *
     * 参数就是连接页上那几项：链路选择、WiFi 地址、蓝牙设备、token、会话模式、执行身份。
     * 阶段 1 只有「手动 IP 直连」一条路，现在补齐蓝牙与自动回退 —— 但**类的结构没变**：
     * 界面只负责收集参数，怎么连、怎么重连都在这里。
     *
     * `btAddress` 为 null 表示用户选的是下拉框第一条「手动输入 IP」，也就是纯 WiFi 那条路。
     */
    fun connect(
        choice: TransportChoice,
        wifiHost: String,
        wifiPort: Int,
        btAddress: String?,
        btName: String,
        token: String,
        shellMode: Boolean,
        elevate: Int,
    ) {
        // A Codex exec-mode transition calls connect() while its launch is
        // pending. Do not interpret that internal replacement as cancellation.
        disconnectInternal(cancelCodex = false)
        lastChoice = choice
        lastWifiHost = wifiHost.trim()
        lastWifiPort = wifiPort
        lastBtAddress = btAddress
        lastBtName = btName
        lastToken = token
        lastShellMode = shellMode
        lastElevate = elevate
        hasLastConnection = true

        val transport = buildTransport(choice, lastWifiHost, wifiPort, btAddress) ?: return
        statusText = appContext.getString(R.string.miuix_connecting, transport.label)

        val view = terminal
        val session = ShellLink(
            transport = transport,
            // 蓝牙链路要把设备名与地址报给服务端（它据此回报设备身份）；
            // WiFi 直连没有设备名，地址就用 host 本身。
            deviceName = if (choice == TransportChoice.WIFI_ONLY) "" else btName,
            deviceAddr = if (choice == TransportChoice.WIFI_ONLY) lastWifiHost else (btAddress ?: lastWifiHost),
            token = token,
            requestedMode = if (shellMode) MODE_SHELL else MODE_EXEC,
            requestedElevate = elevate,
            // ★ 尺寸必须在**构造时**就给：服务端握完手立刻建 PTY，
            //   之后再发 RESIZE 已经晚了 —— PTY 会按默认 80x24 建起来，
            //   远端和本地对「一行多宽」的理解不一致，长输出换行位置对不上，
            //   屏幕上会留下上一段的半截旧字（看着像乱码）。实测踩过。
            //
            //   视图还没组合（用户在连接页点的连接）时用**上次实测的尺寸**，
            //   不要退回 80x24 ✗ —— 那正是上面那个故障的入口 ✓
            cols = if (view?.hasRealSize() == true) view.terminalCols() else lastCols,
            rows = if (view?.hasRealSize() == true) view.terminalRows() else lastRows,
            listener = this,
        )
        link = session
        session.start()
    }

    /**
     * Start Codex on the active device.
     *
     * A persistent shell can receive the command immediately. An exec link is
     * closed and recreated with the same transport, endpoint, token, and
     * identity, asking only for a persistent shell on this new link. The
     * normal session auto-attach callback is skipped for that explicit
     * reconnect so the command cannot land in an unrelated session.
     */
    fun startCodex(projectDirectory: String, dangerouslyBypass: Boolean): Boolean {
        if (codexStarting) return false
        if (!connected || link == null) {
            finishCodexFailure(appContext.getString(R.string.codex_not_connected))
            return false
        }

        val cleanDirectory = projectDirectory.trim()
        val command = try {
            CodexCommandBuilder(remoteShell).build(cleanDirectory, dangerouslyBypass)
        } catch (error: IllegalArgumentException) {
            finishCodexFailure(
                appContext.getString(
                    R.string.codex_invalid_directory,
                    error.message.orEmpty(),
                ),
            )
            return false
        }

        saveCodexProjectDirectory(cleanDirectory)
        codexStartRequest = CodexStartRequest(cleanDirectory, dangerouslyBypass)
        codexStartResult = null
        codexCommand = command
        codexStarting = true
        codexReconnectForStart = grantedMode != MODE_SHELL

        if (!codexReconnectForStart) {
            launchCodexOnPersistentShell()
            return true
        }

        // Preserve the connection parameters before replacing the link. Do
        // not call disconnect(), which would treat this explicit transition
        // as a user cancellation and clear the pending launch.
        val oldLink = link ?: run {
            finishCodexFailure(appContext.getString(R.string.codex_not_connected))
            return false
        }
        link = null
        connected = false
        linkLabel = ""
        lastCommandId = -1
        pendingBanner = null
        pendingLocalText = null
        oldLink.close()

        connect(
            choice = lastChoice,
            wifiHost = lastWifiHost,
            wifiPort = lastWifiPort,
            btAddress = lastBtAddress,
            btName = lastBtName,
            token = lastToken,
            shellMode = true,
            elevate = lastElevate,
        )
        // buildTransport() can reject missing endpoint/device data before a
        // ShellLink exists. That path has no onDisconnected callback to clean
        // up the request, so handle it here.
        if (link == null && codexStarting) {
            val reason = statusText.ifBlank { appContext.getString(R.string.codex_start_failed) }
            finishCodexFailure(appContext.getString(R.string.codex_reconnect_failed, reason))
            return false
        }
        return true
    }

    /** Clear the panel's one-shot result before a new launch. */
    fun clearCodexStartResult() {
        codexStartResult = null
    }

    private fun launchCodexOnPersistentShell() {
        val command = codexCommand ?: run {
            finishCodexFailure(appContext.getString(R.string.codex_start_failed))
            return
        }
        if (!connected || grantedMode != MODE_SHELL || link == null) {
            finishCodexFailure(appContext.getString(R.string.codex_requires_shell))
            return
        }
        link?.sendRaw("$command\r".toByteArray(Charsets.UTF_8))
        codexStartResult = CodexStartResult.Started(command)
        codexStarting = false
        codexReconnectForStart = false
        codexCommand = null
        codexStartRequest = null
        statusText = appContext.getString(R.string.codex_started)
    }

    private fun finishCodexFailure(message: String) {
        val clean = message.ifBlank { appContext.getString(R.string.codex_start_failed) }
        codexStartResult = CodexStartResult.Failed(clean)
        codexStarting = false
        codexReconnectForStart = false
        codexCommand = null
        codexStartRequest = null
        statusText = clean
        appendSystem(clean)
    }

    /**
     * 按用户选的链路造传输对象。
     *
     * **选不出来就返回 null 并提示，绝不偷偷换另一条** —— 用户选「只用 WiFi」
     * 时地址是空的，说明他还没填；这时悄悄退回蓝牙，他会以为自己在走 WiFi
     * （原版对此有明确注释，是刻意的行为）。
     */
    private fun buildTransport(
        choice: TransportChoice,
        wifiHost: String,
        wifiPort: Int,
        btAddress: String?,
    ): ShellTransport? {
        val wifi = { TcpTransport(wifiHost, wifiPort) }
        // 注意这里的两层结构：外层 `let` 的返回值是 `(() -> ShellTransport)?`
        // （设备拿不到就整体给 null），内层才是真正造 transport 的 lambda。
        // 别写成 `return@let null` —— 那返回的是**内层** lambda，类型对不上。
        val bt: (() -> ShellTransport)? = btAddress?.let { addr ->
            val adapter = (appContext.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager)?.adapter
            val device = adapter?.getRemoteDevice(addr)
            if (device == null) {
                statusText = appContext.getString(R.string.miuix_bt_unavailable)
                null
            } else {
                { BluetoothTransport(device, ShellLink.DEFAULT_UUID) }
            }
        }

        return when (choice) {
            TransportChoice.WIFI_ONLY -> {
                if (wifiHost.isEmpty()) {
                    statusText = appContext.getString(R.string.miuix_need_host)
                    null
                } else {
                    wifi()
                }
            }
            TransportChoice.BT_ONLY -> bt?.invoke() ?: run {
                // ⚠️ 这条提示原来只有一句「请先选一台已配对的设备」✗ —— 两处都不准：
                // 1. 用户可能是**选了手动 IP**（那是 WiFi 的目标）却把链路留在蓝牙上 ✓
                // 2. 用户可能正在看**没配对**的设备 —— 那种设备照样能连（走无需配对的通道，
                //    原版就是这么做的 ✓），说"已配对"等于把人劝退 ✗
                // 所以按实际情形分开说 ✓（用户 2026-10-04 指出）
                statusText = if (wifiHost.isNotEmpty()) {
                    appContext.getString(R.string.miuix_bt_but_manual_ip)
                } else {
                    appContext.getString(R.string.miuix_need_device)
                }
                null
            }
            TransportChoice.AUTO -> when {
                // 自动：填了地址就先试 WiFi，失败退蓝牙；没填地址直接蓝牙
                wifiHost.isNotEmpty() && bt != null -> FallbackTransport(wifi(), bt())
                wifiHost.isNotEmpty() -> wifi()
                bt != null -> bt()
                else -> {
                    statusText = appContext.getString(R.string.miuix_need_host)
                    null
                }
            }
        }
    }

    /**
     * **按「连接设置」里当前那套参数直接连** ✓（第 129 轮，用户要求 ✓）
     *
     * 起因：终端页右上角那颗按钮原来是「去连接」= 只跳到连接页 ✗ ——
     * 用户原话："应该直接连接连接设置中选中的设备，而不是「去连接」" ✓
     *
     * 参数全部取自**存盘的那一份** ✓（和「连接设置」页打开时读的是同一批键 ✓）：
     * 链路（`transport`）、执行端 IP / 端口、蓝牙设备地址与名字、token、执行身份 ✓
     * —— 用户在连接页选好设备、填好 IP、点过身份之后 ✓ 在终端页点一下就能连 ✓
     *
     * 两道闸和连接页**一模一样** ✗（不能这边松那边紧 ✓）：
     *   * 空 token：除非开了「允许 token 为空」✓ 否则先说清楚再连 ✓
     *   * 「只走 WiFi」但 IP 是空的 / 其它链路上既没有蓝牙设备也没有 IP ✓ → 当场报错 ✓
     *
     * @return 真的发起了连接 → true；参数不够（原因已写进状态行 ✓）→ false
     */
    fun connectSaved(): Boolean {
        val choice = loadTransport()
        val host = loadWifiHost()
        val port = loadWifiPort()
        val addr = loadDeviceAddress()
        val name = loadDeviceName()
        val token = loadToken()
        if (token.isBlank() && !loadAllowEmptyToken()) {
            note(appContext.getString(R.string.miuix_token_empty_blocked))
            return false
        }
        if (choice == TransportChoice.WIFI_ONLY) {
            if (host.isBlank()) {
                note(appContext.getString(R.string.miuix_need_host))
                return false
            }
        } else if (addr.isNullOrBlank() && host.isBlank()) {
            note(appContext.getString(R.string.miuix_need_device))
            return false
        }
        // 记下"这台设备这次用哪个 IP" ✓ 和连接页一致（下次设备行右边就能看到 ✓）
        if (!addr.isNullOrBlank() && host.isNotBlank()) saveDeviceIp(addr, host)
        connect(
            choice = choice,
            wifiHost = host,
            wifiPort = port,
            btAddress = addr,
            btName = name,
            token = token,
            shellMode = loadShellDefault(),
            elevate = loadElevate(),
        )
        return true
    }

    /** 只重连、不改参数（远端 shell 退出后的自动重连用）。 */
    private fun reconnect() {
        connect(
            choice = lastChoice,
            wifiHost = lastWifiHost,
            wifiPort = lastWifiPort,
            btAddress = lastBtAddress,
            btName = lastBtName,
            token = lastToken,
            shellMode = lastShellMode,
            elevate = lastElevate,
        )
    }

    fun disconnect() {
        disconnectInternal(cancelCodex = true)
    }

    private fun disconnectInternal(cancelCodex: Boolean) {
        if (cancelCodex && codexStarting) {
            finishCodexFailure(appContext.getString(R.string.codex_cancelled))
        }
        val current = link ?: run {
            connected = false
            linkLabel = ""
            remoteShell = ""
            return
        }
        link = null
        connected = false
        remoteShell = ""
        lastCommandId = -1
        // 等着的横幅跟着会话一起作废：连接已经没了，再打就是往空气里写 ✓
        pendingBanner = null
        pendingLocalText = null
        current.close() // handshaken 为假时它不会发 BYE，服务端不会报错
    }

    // -----------------------------------------------------------------------
    // 输入
    // -----------------------------------------------------------------------

    /**
     * 发一条命令（EXEC 帧）。**不加换行** —— 命令由服务端解释执行，不是写 PTY stdin。
     *
     * `timeoutMs` 传 0 表示「用设置里的默认超时」：0 本身在协议里也是「用服务端默认」，
     * 但用户可能在设置页填了一个值，那就不该被悄悄忽略（设置写了没人读 = 死设置）。
     */
    fun sendCommand(command: String, timeoutMs: Int = 0) {
        val current = link ?: return
        if (command.isBlank()) return
        val effectiveTimeout = if (timeoutMs == 0) loadTimeoutDefault() else timeoutMs
        if (grantedMode != MODE_SHELL) {
            // 只有 exec 模式才本地回显：shell 模式下 PTY 自己会回显，
            // 本地再写一遍就是重复，而且那是远端的屏幕、不该我们写。
            appendLocal(appContext.getString(R.string.out_command, command))
        }
        lastCommandId = current.sendCommand(command, effectiveTimeout)
    }

    fun cancel() {
        val current = link ?: return
        if (lastCommandId >= 0) {
            current.cancel(lastCommandId)
            appendSystem(appContext.getString(R.string.out_cancel_sent, lastCommandId))
        }
    }

    /**
     * 按键行 / 终端自己的原始字节（方向键、ESC、粘滞 CTRL 组合出来的控制字符……）。
     *
     * **只在 shell 模式放行**：exec 模式下没有常驻进程接着这些字节，服务端会回
     * 「no running command with that id」，点几下屏幕就被错误刷满（看起来像「漏字」）。
     */
    fun sendRaw(bytes: ByteArray) {
        if (grantedMode != MODE_SHELL) return
        link?.sendRaw(bytes)
    }

    /** 终端尺寸变化 → 告诉服务端重排。同样只在 shell 模式放行（没有 PTY 就没有尺寸可谈）。 */
    // 去抖用的暂存（见 sendResize 注释）
    private var pendingCols = 0
    private var pendingRows = 0
    private var resizePosted = false
    private val resizeHandler = android.os.Handler(android.os.Looper.getMainLooper())

    fun sendResize(cols: Int, rows: Int, immediate: Boolean = false) {
        if (grantedMode != MODE_SHELL) return
        // **去抖 250ms** ✗ —— 这是用户反馈"放大缩小时冒出一堆像按了回车的提示行"的根因 ✓
        //
        // 链路：捏合 → `setTextSize` → `measureCell` → `syncSizeToView` → `onResize` →
        // 每一次**微小的字号变化**都会发一条 RESIZE ✗ 而服务端**每收到一条 RESIZE 就重画一次提示符** ✓
        // 于是一次捏合能刷出十几行提示 ✓ 中间的过渡尺寸本来也没有意义 ✓
        // 只在最后一次变化后 250ms 发一条即可 ✓
        //
        // `immediate = true` 是给**会话刚开始**那次用的：那时只有一条 RESIZE、
        // 而且横幅在等它（见 [pendingBanner]），没有必要再等 250ms ✓
        pendingCols = cols
        pendingRows = rows
        if (immediate) {
            resizeHandler.removeCallbacksAndMessages(null)
            resizePosted = false
            deliverResize()
            return
        }
        if (resizePosted) return
        resizePosted = true
        resizeHandler.postDelayed({
            resizePosted = false
            deliverResize()
        }, RESIZE_DEBOUNCE_MS)
    }

    /**
     * 真的把尺寸发出去，并且**顺手把等着的横幅打出去**。
     *
     * 顺序不能反 ✓：横幅里的环境字段是远端的，但**画**是本地做的（见 [printBanner] ✓）——
     * 而那条"关掉行编辑器"的远端命令要按 PTY 宽度生效 ✓ 所以 RESIZE 仍然先发 ✓。
     */
    private fun deliverResize() {
        val c = pendingCols
        val r = pendingRows
        if (c > 0 && r > 0) {
            lastCols = c
            lastRows = r
            prefs().edit().putInt(KEY_LAST_COLS, c).putInt(KEY_LAST_ROWS, r).apply()
            link?.sendResize(c, r)
        }
        pendingBanner?.let { summary ->
            pendingBanner = null
            printBanner(summary)
        }
    }

    // 横幅的闸门（holdBanner / releaseBanner / cancelBanner）在 2026-10-06 第五次真机
    // 缺陷后**整个删掉了** ✗ —— 因为横幅改成纯本地注入之后，远端再没有任何"清屏序列"
    // 会威胁回放 ✓ 闸门、2 秒兜底、取消逻辑都不需要了 ✓（见 [printBanner] 的注释 ✓）

    /** 中途切换执行身份。没变化就不发 —— 服务端收到相同的值也会重启解释器，把用户的 cd/变量清掉。 */
    fun setElevate(elevate: Int) {
        link?.setElevate(elevate)
    }

    // -----------------------------------------------------------------------
    // 终端字号（缩放）
    //
    // 字号是**本地设置**，和会话无关：没连上也能调。所以这里只负责存盘 / 读取，
    // 真正改字号的是 `TerminalView.setTextSize()`（它顺带会走那条已经修好的
    // resize 通路，把新的行列报给服务端）。
    // -----------------------------------------------------------------------

    /**
     * 文件传输要用：**蓝牙那两条路必须拿到当前会话的 link**。
     *
     * 为什么非要暴露它：蓝牙上传走的是 `nativeFileBeginUpload` + 4ms 泵（`nativeFilePump`
     * 要配合 `link.flushPending()`，而且顺序不能反 ✗），蓝牙下载走的是 `link.requestFileGet`
     * 之后由读循环推来的 `onFileData` 事件流 —— 这三件事全都在 `ShellLink` 上 ✗
     * 也就是说蓝牙传输**不能**像 WiFi 那样独立于会话存在 ✓
     * （WiFi 是另开 TCP 自己握手 ✓ 所以它不需要 link ✓ 这就是两条路结构不同的原因 ✓）
     *
     * 没连接时返回 null ✓ 调用方据此提示「蓝牙传输需要先连上」✓
     */
    fun currentLink(): ShellLink? = link

    /** 配对失败时说话。不能静默 —— 用户会以为按钮坏了。 */
    fun notifyBondFailed(address: String) {
        statusText = appContext.getString(R.string.miuix_bond_failed, address)
    }

    /** 记下用户捏合 / 按 ``A±`` 之后的字号。 */
    fun setZoomTextSize(px: Float) {
        prefs().edit().putFloat(KEY_TEXT_SIZE_PX, px).apply()
    }

    /** 上次用的字号；没存过就用 `MiuixTerminal` 的默认值（30f，和加缩放之前一致）。 */
    fun savedTextSizePx(): Float =
        prefs().getFloat(KEY_TEXT_SIZE_PX, MiuixTerminal.DEFAULT_TEXT_SIZE_PX)

    private fun prefs() = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    // -----------------------------------------------------------------------
    // 连接设置的持久化
    //
    // 原版把这些都存盘（token / 设备 / 传输方式 / 身份 / 地址 / 端口），重开 App
    // 不用重填。这里照做，只是换了个 prefs 文件名（-m 版和原版不共享设置）。
    // -----------------------------------------------------------------------

    fun saveWifiHost(v: String) = prefs().edit().putString(KEY_WIFI_HOST, v).apply()
    fun loadWifiHost(): String = prefs().getString(KEY_WIFI_HOST, "") ?: ""

    fun saveWifiPort(v: Int) = prefs().edit().putInt(KEY_WIFI_PORT, v).apply()

    /**
     * **终端通道**端口，默认 **8900**。
     *
     * ⚠️ 和文件传输的端口是**两个不同的东西**，原版就是分开的
     * （`wifi_terminal_port` = 8900，`wifiPortInput` = 8899）：
     * 传大文件会同时开几十条连接，挤在终端的监听队列上会让终端敲一个字都要排队。
     */
    fun loadWifiPort(): Int = prefs().getInt(KEY_WIFI_PORT, 8900)

    /** **文件传输**端口，默认 **8899**。和终端的分开，理由见上。 */
    fun loadFilePort(): Int = prefs().getInt(KEY_FILE_PORT, 8899)

    fun saveFilePort(v: Int) = prefs().edit().putInt(KEY_FILE_PORT, v).apply()

    fun saveToken(v: String) = prefs().edit().putString(KEY_TOKEN, v).apply()
    fun loadToken(): String = prefs().getString(KEY_TOKEN, "") ?: ""

    /**
     * Codex's working directory is remembered per remote device. An empty
     * value is meaningful and means "inherit the shell's current directory".
     */
    fun saveCodexProjectDirectory(v: String) {
        prefs().edit().putString(
            "$KEY_CODEX_PROJECT_DIR/${codexDeviceScope()}",
            v.trim(),
        ).apply()
    }

    fun loadCodexProjectDirectory(): String =
        prefs().getString("$KEY_CODEX_PROJECT_DIR/${codexDeviceScope()}", "").orEmpty()

    private fun codexDeviceScope(): String {
        val choice = if (hasLastConnection) lastChoice else loadTransport()
        val address = if (hasLastConnection) lastBtAddress else loadDeviceAddress()
        val host = if (hasLastConnection) lastWifiHost else loadWifiHost()
        val port = if (hasLastConnection) lastWifiPort else loadWifiPort()
        return if (choice != TransportChoice.WIFI_ONLY && !address.isNullOrBlank()) {
            "bt/${address.uppercase(java.util.Locale.ROOT)}"
        } else {
            "wifi/${host.lowercase(java.util.Locale.ROOT)}:$port"
        }
    }

    fun saveTransport(v: TransportChoice) = prefs().edit().putString(KEY_TRANSPORT, v.name).apply()

    fun loadTransport(): TransportChoice = runCatching {
        TransportChoice.valueOf(prefs().getString(KEY_TRANSPORT, TransportChoice.AUTO.name)!!)
    }.getOrDefault(TransportChoice.AUTO)

    fun saveRemotePath(v: String) = prefs().edit().putString(KEY_REMOTE_PATH, v).apply()
    fun loadRemotePath(): String = prefs().getString(KEY_REMOTE_PATH, "/sdcard/Download") ?: "/sdcard/Download"

    /**
     * 上次**真的读成功**的那个目录（浏览器用）。
     *
     * 有了它，点「浏览」在路径栏空着时能回到用户上次待的地方 ✓（跨重启有效 ✓），
     * 不用再去"猜"路径栏里那串字是文件还是目录 ✗ —— 那个猜法会挡住正常访问 ✓
     */
    fun saveLastBrowse(v: String) = prefs().edit().putString(KEY_LAST_BROWSE, v).apply()
    fun loadLastBrowse(): String = prefs().getString(KEY_LAST_BROWSE, "") ?: ""

    /** 并行传输的线程数。注意它是**上限**不是硬性条数（见 TransferPage 里的注释）。 */
    fun saveThreads(v: Int) = prefs().edit().putInt(KEY_THREADS, v).apply()
    fun loadThreads(): Int = prefs().getInt(KEY_THREADS, 4)

    /** 默认是否用常驻 shell。连接页发起时会读它。 */
    fun saveShellDefault(v: Boolean) = prefs().edit().putBoolean(KEY_SHELL_DEFAULT, v).apply()
    fun loadShellDefault(): Boolean = prefs().getBoolean(KEY_SHELL_DEFAULT, true)

    /**
     * 是否**允许 token 为空**就连。
     *
     * 默认**关** ✓ —— 原客户端就是这个行为（`MainActivity.allowEmptyToken()`，
     * 空着点连接先弹一句提醒，怕用户忘了填 ✓）。迁移到 MIUIX 时这个开关**丢了** ✗，
     * 用户第 80 轮要求「把允许 token 为空加回来」✓
     *
     * 打开之后空 token 直接连 ✓ —— 只在**执行端本身没设 token** 时才需要 ✓
     */
    fun saveAllowEmptyToken(v: Boolean) = prefs().edit().putBoolean(KEY_ALLOW_EMPTY_TOKEN, v).apply()
    fun loadAllowEmptyToken(): Boolean = prefs().getBoolean(KEY_ALLOW_EMPTY_TOKEN, false)

    /**
     * 设备列表里**藏起耳机 / 音箱 / 车载**（默认**开** ✓ —— 这就是原来的写死行为 ✓）。
     *
     * 打开时列表干净 ✓ 但万一真拿音箱当执行端（能刷机的那种 ✗），关掉它就能看见 ✓
     */
    fun saveHideAudio(v: Boolean) = prefs().edit().putBoolean(KEY_HIDE_AUDIO, v).apply()
    fun loadHideAudio(): Boolean = prefs().getBoolean(KEY_HIDE_AUDIO, true)

    /**
     * 藏起**没有名称**的蓝牙设备（默认**关** ✓）。
     *
     * 关着：那类设备显示成一串 MAC 地址 ✓（丑但能选 ✓ —— 有些执行端就是没设名字 ✓）
     * 打开：整条不显示 ✓ 列表更干净 ✓
     */
    fun saveHideUnnamed(v: Boolean) = prefs().edit().putBoolean(KEY_HIDE_UNNAMED, v).apply()
    fun loadHideUnnamed(): Boolean = prefs().getBoolean(KEY_HIDE_UNNAMED, false)

    /**
     * **文件传输通道**（用户 2026-10-04 要的可选项）。
     *
     * 与「链路」（`KEY_TRANSPORT`：终端会话走哪条）**分开存** ✗ —— 两者本来就该能分开选 ✓：
     * 终端会话可以走蓝牙 ✓ 而传文件走 WiFi ✓（反之也行 ✓）
     *
     * * `AUTO`（默认）= **先 WiFi 后蓝牙** ✓（填了执行端 IP 就用 WiFi ✓）
     * * `WIFI_ONLY` = 只走 WiFi 文件通道（8899）✓
     * * `BT_ONLY` = 只走会话链路（蓝牙 RFCOMM）✓
     */
    /**
     * 文件传输通道是连接设置页和传输页共同编辑的一份状态。
     *
     * 之前两个页面各自 `remember { loadXferChannel() }`，偏好虽然写成功，
     * 已经组合过的另一页却继续显示和使用旧值。把它放进会话对象后，两个页面
     * 订阅同一个 Compose 状态，点击任一页会立即更新另一页。
     */
    var xferChannel by mutableStateOf(loadXferChannel())
        private set

    fun saveXferChannel(v: TransportChoice) {
        xferChannel = v
        prefs().edit().putString(KEY_XFER_CHANNEL, v.name).apply()
    }

    fun loadXferChannel(): TransportChoice = runCatching {
        TransportChoice.valueOf(prefs().getString(KEY_XFER_CHANNEL, TransportChoice.AUTO.name)!!)
    }.getOrDefault(TransportChoice.AUTO)

    /**
     * 是否**保留远端 shell 的行编辑器**（提示符上 ↑/↓ 调历史）。
     *
     * 默认**关** ✗：mksh 的行编辑器自己画行 —— 行宽超过一屏时用
     * `\r` + 空格 + `<` + 一串 `\b` 横向滚动重画，那些字节本机画出来就是
     * "半截 + 重复"的碎片 ✗（第 66–67 轮实测，原始字节见 docs/miuix-progress.md §11）。
     * 关掉后回显交给行规程（`n_tty`）✓ 它的列计数与本地**完全一致** ✓ 长命令干干净净 ✓
     * 代价：提示符上 ↑/↓ 失效 ✗（`history` 命令照旧可用 ✓）—— 想要就打开这个开关 ✓
     *
     * 只在**连接时**（printBanner）读取，所以改了要下次连接生效 ✓
     */
    fun saveKeepLineEditor(v: Boolean) = prefs().edit().putBoolean(KEY_KEEP_EDITOR, v).apply()
    fun loadKeepLineEditor(): Boolean = prefs().getBoolean(KEY_KEEP_EDITOR, false)

    /** 默认超时（毫秒）。0 = 服务端默认；-1 = 不限超时（协议里的 TIMEOUT_NONE）。 */
    fun saveTimeoutDefault(v: Int) = prefs().edit().putInt(KEY_TIMEOUT_DEFAULT, v).apply()
    fun loadTimeoutDefault(): Int = prefs().getInt(KEY_TIMEOUT_DEFAULT, 0)

    fun saveElevate(v: Int) = prefs().edit().putInt(KEY_ELEVATE, v).apply()
    fun loadElevate(): Int = prefs().getInt(KEY_ELEVATE, 0)

    /**
     * **重连后自动附回上次那个会话**（默认**开** ✓ —— 用户 2026-10-06 要的）。
     *
     * 在设置页「连接默认值」里可以关掉 ✓（关掉之后每次重连都是干净的、不带动任何会话 ✓）。
     * 生效时机是**每次握手成功**（含远端 shell 死掉后的自动重连 ✓）——
     * 见 `TerminalSession.onHandshakeDone` 与 `SessionCenter.onHandshake` ✓。
     */
    fun saveAutoAttachSession(v: Boolean) =
        prefs().edit().putBoolean(KEY_AUTO_ATTACH_SESSION, v).apply()

    fun loadAutoAttachSession(): Boolean = prefs().getBoolean(KEY_AUTO_ATTACH_SESSION, true)

    // A remembered session belongs to the selected executor and execution identity.
    private fun sessionScope(): String {
        val address = lastBtAddress
        val endpoint = if (lastChoice != TransportChoice.WIFI_ONLY && !address.isNullOrBlank()) {
            "bt/${address.uppercase(java.util.Locale.ROOT)}"
        } else {
            "wifi/${lastWifiHost.lowercase(java.util.Locale.ROOT)}:$lastWifiPort"
        }
        return "$endpoint/$lastElevate"
    }

    fun saveLastSession(id: String, token: String) {
        val scope = sessionScope()
        prefs().edit()
            .putString("$KEY_LAST_SESSION_ID/$scope", id)
            .putString("$KEY_LAST_SESSION_TOKEN/$scope", token)
            .apply()
    }

    fun loadLastSessionId(): String =
        prefs().getString("$KEY_LAST_SESSION_ID/${sessionScope()}", "").orEmpty()

    fun loadLastSessionToken(): String =
        prefs().getString("$KEY_LAST_SESSION_TOKEN/${sessionScope()}", "").orEmpty()

    fun restoreLegacySession(items: List<SessionInfo>) {
        val scope = sessionScope()
        if (prefs().contains("$KEY_LAST_SESSION_ID/$scope")) return
        val id = prefs().getString(KEY_LAST_SESSION_ID, "").orEmpty()
        if (items.none { it.id == id && it.elevate == lastElevate }) return
        val token = loadSessionToken(id).ifBlank {
            prefs().getString(KEY_LAST_SESSION_TOKEN, "").orEmpty()
        }
        if (token.isBlank()) return
        saveSessionToken(id, token)
        saveLastSession(id, token)
    }

    /**
     * **当前这条连接的**附着令牌（`HelloOk` 里执行端发下来的 `attach_token` ✓）。
     *
     * ⚠️ 语义要说清楚（2026-10-06 真机缺陷的根子）✗：执行端的令牌是
     * **每次握手按连接生成**的 ✓ 而校验时比的是**那条会话自己的**令牌 ✓
     * —— 也就是「创建这条会话的那次连接」的令牌 ✓。所以：
     *   * 这个键 = **本次连接**的令牌 ✓（要用它去附**本机这次新建的那条会话** ✓）
     *   * 要附**上次那条会话**，得用 [loadLastSessionToken]（那条会话自己的 ✓）
     * 拿本次连接的令牌去附上次的会话 ⇒ 执行端必然回
     * `rejected a bad attach token` ✓（真机日志原文 ✓）。
     *
     * **不进日志、不进 `SESSION_LIST`、不进界面** ✓ —— 令牌是凭据 ✓
     * 它只落在本 App 的 `SharedPreferences` 里 ✓ 明文（真要防"拿到手机就能附着"
     * 得上 `EncryptedSharedPreferences` ✓ 超出本轮范围 ✓）。
     */
    fun saveAttachToken(v: String) = prefs().edit().putString(KEY_ATTACH_TOKEN, v).apply()

    fun loadAttachToken(): String = prefs().getString(KEY_ATTACH_TOKEN, "") ?: ""

    /**
     * **本次连接自己的自动会话**（协议 `SESSION_LIST` 里 `own = 1` 的那一条 ✓）。
     *
     * 和 [loadLastSessionId] 的区别（2026-10-06 真机验收后分开的 ✗）：
     *   * [loadLastSessionId] = **要回到哪儿**：上次待着的那个会话 ✓
     *     重启之后自动附回靠它 ✓ 所以它**不能**每次握手都被本次的新会话覆盖 ✗
     *     （覆盖了就永远回不到上次那个会话 ✓ 保活承诺直接作废 ✗）
     *   * 这一对 = **这条连接刚拿到的那条干净会话** ✓ 每次握手都更新 ✓
     *     —— 上次那个会话已经没了的时候，就用它当新家 ✓
     *
     * 认领靠的是协议硬判据 `own = 1` ✓ 不再靠猜 ✓ 也不靠任何状态判断 ✓。
     */
    fun saveOwnSessionId(v: String) = prefs().edit().putString(KEY_OWN_SESSION_ID, v).apply()

    fun loadOwnSessionId(): String = prefs().getString(KEY_OWN_SESSION_ID, "") ?: ""

    /** 本次连接自动会话的令牌（= 握手时那份 ✓ 和 [loadOwnSessionId] 配对 ✓）。 */
    fun saveOwnSessionToken(v: String) = prefs().edit().putString(KEY_OWN_SESSION_TOKEN, v).apply()

    fun loadOwnSessionToken(): String = prefs().getString(KEY_OWN_SESSION_TOKEN, "") ?: ""

    /**
     * 会话 id → 该会话的令牌（**小字典** ✓，最多留 [SESSION_TOKEN_CAP] 对）。
     *
     * 为什么不能只留"最后一对" ✗：覆盖层里用户可以附**任何一条**自己以前建的会话 ✓
     * （真机缺陷现场就是"点旧会话 9d558ec9 的附着 ⇒ bad attach token" ✓）——
     * 只有把每一条自己建的会话的令牌都记下来 ✓ 那些会话后来才附得回去 ✓。
     *
     * 为什么只记"自己建的" ✗：令牌只在握手时发给我们 ✓ 我们只知道自己那条会话的 ✓
     * （别人的会话令牌谁也拿不到 ✓ 也不需要 ✓）。
     *
     * ★ 2026-10-06 追加（用户要求 ✓）：这张表要**持久**，因为"每条新建出来的会话
     *   有它自己的附身令牌" ✓ 而引擎里那张同类表**只在内存里、连接一断就没了** ✗ ⇒
     *   用户新建一条会话、跑点东西、杀掉 App 再回来 ⇒ 那条会话就附不回去了 ✓。
     *   所以：本地这张表既落盘 ✓ 又在每次握手之后**整张导入引擎** ✓（见
     *   [exportSessionTokens] 与 `SessionCenter.onHandshake` ✓）。上限也随之放宽到 32 ✓
     *   —— 8 对太小：每建一条会话就多一对 ✓ 淘汰掉的那条以后就再也附不上了 ✓
     *   （32 对 ≈ 3KB 字符串 ✓ 存盘开销可以忽略 ✓）。
     *
     * 格式：`id:hex` 每行一对 ✓（id 与 hex 都是十六进制 ✓ 没有分隔符冲突 ✓）
     * —— 与引擎那张表的格式**完全一致** ✓ 可以直接互导 ✓。
     */
    fun saveSessionToken(id: String, token: String) {
        if (id.isBlank() || token.isBlank()) return
        val entries = loadSessionTokens().toMutableMap()
        entries.remove(id)
        entries[id] = token
        while (entries.size > SESSION_TOKEN_CAP) {
            val oldest = entries.keys.firstOrNull() ?: break
            entries.remove(oldest)
        }
        val text = entries.entries.joinToString("\n") { "${it.key}:${it.value}" }
        prefs().edit().putString(KEY_SESSION_TOKENS, text).apply()
    }

    /** 取某条会话的令牌；没记过就是空串 ✓（这时只能退回用当前连接的令牌 ✓）。 */
    fun loadSessionToken(id: String): String {
        if (id.isBlank()) return ""
        return loadSessionTokens()[id] ?: ""
    }

    /**
     * 整张本地令牌表（`id:hex` 每行一条 ✓ 与引擎那张表同格式 ✓）。
     *
     * 用于**整张导入引擎** ✓（2026-10-06 用户追加的要求 ✓ 见 [saveSessionToken] 的注释 ✓）。
     */
    fun exportSessionTokens(): String = prefs().getString(KEY_SESSION_TOKENS, "") ?: ""

    /**
     * 把引擎导出来的表**合并**进本地表 ✓（同 id 覆盖 ✓ 语义与引擎侧的"合并"一致 ✓）。
     *
     * 为什么需要 ✗：引擎收下我们导入的表之后可能自己又加了条目 ✓（例如本次连接新建的会话 ✓）
     * ⇒ 导出回来合并一次 ⇒ 两边不会越走越偏 ✓ 本地也就拿到了那些新令牌 ✓。
     *
     * ⚠️ 传空串时**什么都不做** ✗ —— 拿空串覆盖本地那份就是把新会话的令牌全丢了 ✓
     * （调用方 `SessionCenter.syncTokenTable` 也做了同样的判断 ✓ 两层都有意为之 ✓）。
     *
     * @return 合并后的整张表（调用方可以只用来打日志 ✓）
     */
    fun mergeSessionTokens(table: String): String {
        val current = exportSessionTokens()
        if (table.isBlank()) return current
        val entries = loadSessionTokens()
        var added = 0
        table.lineSequence().forEach { line ->
            val at = line.indexOf(':')
            if (at <= 0) return@forEach
            val id = line.substring(0, at).trim()
            val token = line.substring(at + 1).trim()
            if (id.isEmpty() || token.isEmpty()) return@forEach
            if (entries[id] != token) added++
            entries.remove(id)
            entries[id] = token
        }
        while (entries.size > SESSION_TOKEN_CAP) {
            val oldest = entries.keys.firstOrNull() ?: break
            entries.remove(oldest)
        }
        val text = entries.entries.joinToString("\n") { "${it.key}:${it.value}" }
        if (added > 0 || text != current) {
            prefs().edit().putString(KEY_SESSION_TOKENS, text).apply()
        }
        return text
    }

    /** 本地令牌表里有几对（日志用 ✓ 不打印令牌本身 ✗）。 */
    fun sessionTokenCount(): Int = loadSessionTokens().size

    // -----------------------------------------------------------------------
    // 会话名称（2026-10-06 用户要的「名称要能自定义」✓）
    //
    // ⚠️ **纯本地** ✗：只存在这台手机的 SharedPreferences 里 ✓ 执行端根本不知道有这回事 ✓
    //    所以换手机 / 重装客户端就会丢 ✓（注释里如实写，不假装它跟着会话走 ✗）。
    //    **id 才是执行端的事实** ✓ 名称只是我们给它起的别名 ✓ 界面上两者同时显示 ✓。
    //
    // 格式与 `session_tokens` **完全一致** ✓：每行 `会话id:名称` ✓ 行间换行 ✓
    // 解析按**第一个冒号**切分 ✓ 所以名称里带冒号也不会写坏 / 读错 ✓。
    // -----------------------------------------------------------------------

    /**
     * 取某条会话的名称；没起过名就是空串 ✓（界面据此回退显示短 id ✓）。
     *
     * 表里出现"执行端已经不认识的 id"**不报错、不显示给用户** ✓ ——
     * 它只是静静躺在表里 ✓（界面只按当前列表里的 id 去查 ✓ 查不到就是没名字 ✓）。
     */
    fun loadSessionName(id: String): String {
        if (id.isBlank()) return ""
        return loadSessionNames()[id] ?: ""
    }

    /**
     * 记下 / 改掉某条会话的名称 ✓ 传**空串 = 删掉这条别名** ✓（界面回到显示短 id ✓）。
     *
     * 写入前做**清洗** ✗（用户自由输入，不能把这张表写坏 ✓）：
     *   * 换行 / 回车 ⇒ 空格 ✓（它们是行分隔符，留着会把一条名字拆成两条 ✓）
     *   * 半角冒号 ⇒ 全角冒号 ✓（第一个冒号是分隔符，名称里再出现就会读错 ✓
     *     换全角既不影响观感、也没有歧义 ✓）
     *   * 首尾空白去掉 ✓；长度按**字符数**截到 [SESSION_NAME_MAX] ✓（不是字节 ✗ ——
     *     中文一个字算一个 ✓ 与用户在输入框里数的数一致 ✓）
     *
     * 表最多留 [SESSION_NAME_CAP] 条 ✓ 超了淘汰**最早写进去**的那条 ✓
     * —— 这张表里只有名称 ✓ 清理不会碰到别的东西 ✓。
     */
    fun saveSessionName(id: String, name: String) {
        if (id.isBlank()) return
        val entries = loadSessionNames().toMutableMap()
        val clean = sanitizeSessionName(name)
        entries.remove(id)
        if (clean.isNotEmpty()) entries[id] = clean
        while (entries.size > SESSION_NAME_CAP) {
            val oldest = entries.keys.firstOrNull() ?: break
            entries.remove(oldest)
        }
        writeSessionNames(entries)
    }

    /** 当前存着几条名称（日志用 ✓）。 */
    fun sessionNameCount(): Int = loadSessionNames().size

    /** 整张名称表（界面只用 [loadSessionName] 逐条查 ✓ 这个是给"内存镜像"一次性加载用 ✓）。 */
    fun sessionNames(): Map<String, String> = loadSessionNames()

    /**
     * 名称清洗（见 [saveSessionName] ✓）—— 界面输入时与落盘前**都**走它 ✓。
     *
     * ★ 2026-10-06 协议字段改造后多了一条**硬要求** ✗：名称既会作为 `SESSION_RENAME`
     *   的参数 ✓、也会作为 `SESSION_INFO` 的**第 15 个字段**出现在一条 **TAB 分隔**的
     *   字段行里 ✓ ⇒ 名称里带 TAB 会把那条字段行拆坏 ✗（对方的解析器会把半截名字
     *   当成第 16 个字段 ✓）。所以 TAB 与换行一样，一律换成空格 ✓。
     *   同理：换行 / 回车是**行**分隔符 ✓ 半角冒号是本地表的**字段**分隔符 ✓（换全角 ✓）。
     */
    fun sanitizeSessionName(name: String, trim: Boolean = true): String {
        val singleLine = name.replace('\n', ' ')
            .replace('\r', ' ')
            .replace('\t', ' ')
            .replace(':', '：')
        return (if (trim) singleLine.trim() else singleLine).take(SESSION_NAME_MAX)
    }

    private fun writeSessionNames(entries: Map<String, String>) {
        val text = entries.entries.joinToString("\n") { "${it.key}:${it.value}" }
        prefs().edit().putString(KEY_SESSION_NAMES, text).apply()
    }

    private fun loadSessionNames(): LinkedHashMap<String, String> {
        val text = prefs().getString(KEY_SESSION_NAMES, "") ?: ""
        val out = LinkedHashMap<String, String>()
        text.lineSequence().forEach { line ->
            // 按**第一个**冒号切分 ✓ 名称里万一有冒号也不会读错 ✓
            val at = line.indexOf(':')
            if (at <= 0) return@forEach
            val id = line.substring(0, at).trim()
            val name = line.substring(at + 1).trim()
            if (id.isNotEmpty() && name.isNotEmpty()) out[id] = name
        }
        return out
    }

    private fun loadSessionTokens(): LinkedHashMap<String, String> {
        val text = prefs().getString(KEY_SESSION_TOKENS, "") ?: ""
        val out = LinkedHashMap<String, String>()
        text.lineSequence().forEach { line ->
            val at = line.indexOf(':')
            if (at <= 0) return@forEach
            val id = line.substring(0, at).trim()
            val token = line.substring(at + 1).trim()
            if (id.isNotEmpty() && token.isNotEmpty()) out[id] = token
        }
        return out
    }

    /**
     * 记住上次用的设备（地址 + 名字两个都存）。
     *
     * **为什么要存名字**：安卓会给设备随机化蓝牙地址，同一台平板重新配对后地址就变了；
     * 只认地址的话下次启动找不回它，会悄悄退回列表第一项（原版实测连到了耳机上）。
     */
    fun saveDevice(address: String, name: String) = prefs().edit()
        .putString(KEY_DEVICE_ADDR, address)
        .putString(KEY_DEVICE_NAME, name)
        .apply()

    fun loadDeviceAddress(): String? = prefs().getString(KEY_DEVICE_ADDR, null)
    fun loadDeviceName(): String = prefs().getString(KEY_DEVICE_NAME, "") ?: ""

    /**
     * 记下**某台设备上次连过的 IP**（按蓝牙地址存 ✓ 键名是动态的 `ip_<地址>` ✓）。
     *
     * 为什么需要它：蓝牙 API **拿不到对端的 IP** ✗（BLE/BR 链路里没有这一层 ✓），
     * 而用户想在「连接设置」的设备名右边看到 IP ✓（好确认"连的到底是哪台"）
     * —— 所以只能**记**下来：连成功过的那次用的是哪个 host ✓ 下次就显示它 ✓
     * 没见过就显示空 ✓ **绝不编一个假 IP** ✗（那比空着还糟 ✓）
     */
    fun saveDeviceIp(address: String, ip: String) {
        if (address.isBlank() || ip.isBlank()) return
        prefs().edit().putString(KEY_DEVICE_IP_PREFIX + address, ip.trim()).apply()
    }

    fun loadDeviceIp(address: String): String =
        prefs().getString(KEY_DEVICE_IP_PREFIX + address, "") ?: ""

    // -----------------------------------------------------------------------
    // 本地往终端写字 —— 两个入口，语义严格分开
    // -----------------------------------------------------------------------

    /**
     * 本地文字进终端。
     *
     * 两步都是踩出来的：
     *   1. 先 `dropPendingInput()`：远端可能停在半个转义序列中间（解释器死亡、
     *      连接断开时很常见），不先清掉，我们这句话会被当成它的参数**吃掉** ——
     *      「吞字」就是这么来的；半截 UTF-8 还会拼成乱码。
     *   2. `\n` → `\r\n`：终端语义里 LF 只往下走一行、**不回列**。PTY 的输出会被
     *      行规程自动转 CRLF，只有 App 自己拼的文本是裸 `\n`，不补每行都往右偏移。
     */
    private fun appendLocal(text: String) {
        val view = terminal ?: return
        // ★ 换掉自研 View 之后这里简化了（第 132 轮）：
        //   Termux 的仿真器**没有"本地/远端"之分** —— 喂进去的字节它照样渲染 ✓
        //   所以本地系统消息走同一条路（`appendRemoteBytes`）即可 ✓
        //   原来那句 `dropPendingInput()`（丢掉半个转义序列）换成一个 SGR 复位 +
        //   CRLF 前缀 ✓：既把可能悬着的属性清掉 ✓ 又保证从行首开始写 ✓
        // ★ 自己拼的话**必须先回到行首** ✗（用户 2026-10-05 指出）
        // 原来是直接喂文字 ✓ → 提示符后面还停着光标 ✓
        // 于是"远端 shell 已退出，正在重连…"这句话**接在提示符后面** ✓
        // 长一点还会被折成两行（用户截图就是 `# 远端 shel` + `l 已退出…` ✓）
        val body = "\u001b[0m\r\n" + text + "\r\n"
        view.appendRemoteBytes(body.toByteArray(Charsets.UTF_8))
    }

    /**
     * 系统消息。
     *
     * **活的 PTY 里一个字都不能进屏幕**：那块屏幕属于远端 shell，我们插进去的字
     * 会和它自己的输出叠在一起（实测过：切换身份的横幅压在新提示符上）。
     * 所以活着的时候只更新状态行 + 冒一句话；没连上或 exec 模式下才写进终端留档。
     */
    private fun appendSystem(text: String) {
        val view = terminal
        if (connected && grantedMode == MODE_SHELL && view != null) {
            val trimmed = text.trim()
            statusText = trimmed
            onSystemMessage?.invoke(trimmed)
            return
        }
        appendLocal(text)
    }

    // -----------------------------------------------------------------------
    // ShellLink.Listener —— 注意：全部来自读取线程
    // -----------------------------------------------------------------------

    override fun onHandshake(mode: Int, summary: String) {
        main.post {
            // ★ 新一代会话开始 ✓ —— 在**这一刻**就 +1 ✗：
            // 上一代那条迟到的 Exit 之后再来，就会被 [onRemoteShellExited] 丢掉 ✓
            handshakeGen++
            grantedMode = mode
            connected = true
            connectedAtMs = SystemClock.elapsedRealtime()
            linkLabel = link?.linkLabel() ?: ""
            sessionInfo = summary

            // 新会话：把仿真器复位（上一场的屏幕与半截转义序列都不该留到这一场）。
            // 换 Termux 之后就是一句 `reset()` ✓ —— 它自己会清屏并把解析状态归零 ✓
            terminal?.resetEmulator()

            val fields = parseHandshake(summary)
            remoteShell = fields["shell"].orEmpty()
            val server = versionOnly(fields["server"])
            // ★ 会话保活（协议 v2）：执行端授予的**协议版本**与保活标记 ✓
            //   界面靠它们判断"这台执行端能不能看会话"（`ShellLinkSessionApi.available` ✓）——
            //   不写死 true ✗：执行端同时接受 v1 与 v2 客户端 ✓ 拿 v1 当"支持"会让
            //   在线会话那一块永远空着 ✓ 用户只会以为功能坏了 ✗。
            //   `version=` 就是 `Message::HelloOk.version`（= 执行端自己的 PROTOCOL_VERSION ✓）。
            serverProtocolVersion = fields["version"]?.trim()?.toIntOrNull() ?: 0
            serverKeepAlive = fields["keepalive"]?.trim()?.let { it == "1" || it.equals("true", true) } == true
            // Save the token issued for this handshake. The previous session has its own token.
            val connTokenHex = link?.sessionExportToken().orEmpty()
            saveAttachToken(connTokenHex)
            // ──────────────────────────────────────────────────────────────────────
            val modeLabel = appContext.getString(
                if (mode == MODE_SHELL) R.string.mode_label_shell else R.string.mode_label_exec,
            )
            val serverText = server ?: appContext.getString(R.string.server_unknown)
            statusText = appContext.getString(R.string.connected_line, modeLabel, serverText)

            if (mode == MODE_SHELL) {
                // shell 模式横幅不本地写，让远端自己 echo（见 printBanner）——
                // 但**必须等尺寸确定**：远端的折行宽度就是 PTY 宽度，
                // PTY 还是 80 列时打出来的横幅本地按 56 列画，行首会错位 ✓
                //
                // ★ 2026-10-06（真机缺陷第五次）：横幅改成**纯本地注入** ✓
                //   远端那条 printf 清屏命令整个不要了 ✓（见 printBanner 的注释 ✓）
                pendingBanner = summary
                val view = terminal
                if (view != null && view.hasRealSize()) {
                    sendResize(view.terminalCols(), view.terminalRows(), immediate = true)
                }
            } else {
                val view = terminal
                if (view == null) pendingLocalText = summary else appendLocal(summary)
            }

            // An explicit Codex launch owns this handshake. In particular,
            // do not let SessionCenter auto-attach the old session before the
            // Codex command reaches the newly created PTY.
            if (codexStarting && codexReconnectForStart) {
                if (mode != MODE_SHELL) {
                    finishCodexFailure(appContext.getString(R.string.codex_requires_shell))
                } else {
                    launchCodexOnPersistentShell()
                }
                return@post
            }

            // 尺寸的补报有两条路，都在别处：
            //   * 视图已经挂上 → 上面那句 `sendResize(..., immediate = true)`
            //   * 视图还没挂上 → 挂上时由 `terminal` 的 setter 补（它也要先看真实尺寸）
            // 这里**不要**再发一条：服务端每收到一条 RESIZE 就重画一次提示符，
            // 多一条就多一行提示 ✓
            //
            // ★ 放在**最后** ✗：`SessionCenter` 的自动附回要靠"屏已经清空、状态已经写完"
            //   这个前提 ✓ 抢在 resetEmulator 前面调就等于对着旧屏幕做决定 ✓
            onHandshakeDone?.invoke()
        }
    }

    override fun onOutput(id: Int, bytes: ByteArray, isError: Boolean) {
        // payload 是**原始字节**，不在这里做 UTF-8 解码：解码会弄坏 cat 出来的二进制，
        // 也会把被拆包的多字节汉字切坏。拆包由 Termux 的仿真器自己处理 ✓
        // isError 也刻意不用：PTY 会话里两路本来就合并成一路，插前缀反而破坏排版。
        main.post {
            //   （空判断，没接会话中心时零开销 ✓）
            val view = terminal
            if (view == null) {
                // 还没挂上视图 → 缓存（合并 + 限长）。**绝不能丢** ✗ 见 terminal 的注释 ✓
                val old = pendingOut
                pendingOut = if (old == null) bytes else (old + bytes).takeLast(PENDING_OUT_LIMIT).toByteArray()
            } else {
                view.appendRemoteBytes(bytes)
            }
        }
    }

    override fun onExit(id: Int, code: Int, flags: Int) {
        if (grantedMode != MODE_SHELL) {
            main.post { appendLocal(appContext.getString(R.string.out_exit, code, "", 0)) }
            return
        }
        // shell 模式下的 Exit 只有一个来源：解释器死了（等价于用户敲了 exit）。
        // 此时连接还在但管道里没人接命令，必须断开重连，否则用户对着死屏幕敲什么都没反应。
        //
        // ★ 连**代数**一起带过去 ✗：这条回调是在**读线程**上来的 ✓，
        //   到主线程执行之间可能已经翻篇（自动重连完成 ✓）→ 见 onRemoteShellExited ✓
        val gen = handshakeGen
        main.post { onRemoteShellExited(gen) }
    }

    override fun onFailure(id: Int, code: Int, message: String) {
        main.post {
            if (code == ERROR_UNAUTHORIZED) {
                // ★★ `UNAUTHORIZED` 也要先问一句"这是不是某条会话操作的失败" ✗✗
                //   （2026-10-06 真机缺陷第十三次 ✓ 行号级的真凶就在这个 if 里 ✓）
                //
                // 为什么 ✗：执行端拒绝一次**附着**（旧会话令牌不对 ✓）回的正是
                // `UNAUTHORIZED` ✓ —— 而这一支以前**到此就结束**了 ✓
                // ⇒ 既不进下面那个 `else`（会话失败转交在那儿 ✓）、也不走
                // `onProtocolError` ✓ ⇒ 会话侧那套在飞记账与 walk 推进一个字节都跑不到 ✓
                // ⇒ 三条候选只能各干等 2.5 秒超时（真机量到 2.503 / 2.502 秒 ✓）。
                //
                // 归属判断复用同一个接线方（[onProtocolErrorClaim] ✓）：它**只在真有
                // 会话操作在飞时才认领** ✓ 认领了 ⇒ 这里**不打**那条连接级提示 ✗
                // —— 用户看到"token 错误：服务端拒绝了这次连接"是**误导** ✓
                // 真正错的是那条旧会话的令牌，不是连接令牌 ✓。
                val claimed = runCatching {
                    onProtocolErrorClaim?.invoke("failure-unauthorized", message)
                }.getOrNull()
                // ★ **列表是唯一的例外** ✓（2026-10-06 收紧 ✓）：
                //
                // 归属链里的**每一条**（attach / newSession / kill / clearLog / detach /
                // rename ✓）都要带**那条会话自己的令牌** ⇒ 令牌不对时执行端回的就是
                // `UNAUTHORIZED` ⇒ 归给那条操作、并且**不打**连接级提示 ✓（否则用户会
                // 以为连接令牌坏了，跑去设置页改 token ✗）。
                //
                // 而**列表不带会话令牌** ⇒ 它被拒只可能是**连接级**的 ✓ ——
                // 最典型的就是"握手刚成功、第一发列表就被判 UNAUTHORIZED" ✓。
                // 那条由接线方判成"不认领"（返回 null ✓）⇒ 这里照下面两行如实报 ✓，
                // 而且**不会**被当成会话失败（列表失败去推进 walk 是错的 ✗）。
                //
                // 诊断行由接线方打（只有它知道归属到了哪条操作 ✓）：
                //   `stage=failure-unauthorized op=<归属或 none> claimed=<yes|no> msg=…`
                if (claimed != null) return@post
                // 没有会话操作在飞（或归属是列表）⇒ 这才是**真的**连接级令牌错
                // （例如用户在设置页把 token 改错后重连 ✓）⇒ 保持原样 ✓
                statusText = appContext.getString(R.string.token_rejected)
                appendSystem(appContext.getString(R.string.token_rejected))
            } else {
                appendSystem(appContext.getString(R.string.out_error, code, message))
                // ★★ 正在等列目录结果时，这条失败**就是列目录的结果** ★★
                //
                // 第 93 轮定位到的那个"偶尔不回"的真身 ✓：
                // 浏览一个**文件**路径（或权限不够的目录）时，执行端回的是**协议级 Error** ✗
                // （`Message::Error` → 客户端 `ShellEvent.Failure` ✓）
                // 而不是 `encode_listing` 那种 `!` 开头的文本 ✗ ——
                // 原来这里只往终端写一行系统消息 ✗，`onFileList` 永远不触发 ✓
                // 于是：浏览器**一直转圈** ✗、第 81 轮做的"退到上级目录重试"也永远等不到信号 ✗
                //
                // 现在把它按 `!` 前缀转给列目录回调 ✓ —— 和"执行端回的 `!` 文本"走同一条路 ✓
                // 传输页那边的 `consumeBtList` 就会：退到上一级重试一次 ✓（正是用户最初报的用法 ✓）
                if (onBtList != null) {
                    onBtList?.invoke("!" + message)
                }
                // 复制 / 移动失败时，用户人在**浏览器页** ✗ 看不到终端里那行 ✓
                // 所以按 `copyPending` 再往传输页转一份（`!` 前缀 = 出错 ✓）
                if (copyPending) {
                    copyPending = false
                    onBtCopy?.invoke("!" + message)
                }
                // ★ 会话/历史：正在等一个**文件读取**的结果时，这条失败就是它的结果 ✓
                // （最典型的是"打不开 sessions/xxx.log：No such file or directory"✓）
                // 不转过去的话，只读回看那边只能干等看门狗超时（十几秒 ✓）才报错 ✗
                if (btFilePending) {
                    btFilePending = false
                    onBtFileFailure?.invoke(message)
                }
                // ★ 会话/历史：正在等一条**会话命令**（列表 / 附着 / 脱附 / 结束 / 清理）的
                //   结果时，这条失败就是它的结果 ✓ —— 用户人在**覆盖层**里 ✗，
                //   终端里那行系统消息他看不见 ✓（和 copyPending 同一个理由 ✓）
                //   典型：附一个已经不存在的会话 ⇒ 执行端回 NotFound ✓
                if (sessionOpPending) {
                    sessionOpPending = false
                    onSessionErrorEvent?.invoke(message)
                }
            }
        }
    }

    /**
     * 协议级错误（服务端的 `Message::Error` ✓）。
     *
     * ★ 2026-10-06 真机缺陷第十二次：**先问一句"这是不是某条会话操作的失败"** ✗ ——
     *   执行端拒绝一次附着回的就是这一条 ✓ 而它**不经过** [onSessionErrorEvent]
     *   （那条是引擎的 `Failure` 事件 ✓ 在另一个分支里 ✓）⇒ 会话侧那套在飞记账、
     *   失败归属、认领推进全都收不到 ✓ ⇒ walk 只能干等超时（真机 2.503 秒一条 ✓）。
     *
     * 判据交给接线方（[onProtocolErrorClaim] ✓）：它只在**确实有会话操作在飞**时才认领 ✓
     * —— 一个都不在飞就是纯协议错误（例如文件浏览失败 ✓）⇒ 走下面原来那套 ✓。
     */
    override fun onProtocolError(message: String) {
        val claimed = runCatching {
            onProtocolErrorClaim?.invoke("protocol-error", message)
        }.getOrNull()
        if (claimed != null) return
        main.post { appendSystem(appContext.getString(R.string.out_protocol_error, message)) }
    }

    override fun onRetrying(attempt: Int, total: Int) {
        main.post { statusText = appContext.getString(R.string.connecting_retry, attempt, total) }
    }

    override fun onDisconnected(source: ShellLink, result: ShellLink.Disconnect) {
        main.post {
            if (link != null && link !== source) return@post
            // ★ 保活：**链路断开不等于解释器退出** ✗（2026-10-06 真机要求 ✓）——
            //   [rapidExitCount] 只该由**真的** `Exit` 事件驱动 ✓（见 [onExit] ✓），
            //   这里顺手归零 ✓ 免得哪天有人在断开路径上补一笔，把"客户端自己断线"
            //   算成"远端 shell 反复退出" ✗（真机事故就是这么锁死用户的 ✗）。
            if (keepAliveOn()) rapidExitCount = 0
            connected = false
            linkLabel = ""
            lastCommandId = -1
            statusText = appContext.getString(result.reasonRes)
            if (!autoReconnecting) {
                val reason = appContext.getString(result.reasonRes)
                appendSystem(appContext.getString(R.string.out_disconnected, reason))
            }
            link = null
            if (codexStarting && codexReconnectForStart) {
                val reason = appContext.getString(result.reasonRes)
                finishCodexFailure(
                    appContext.getString(R.string.codex_reconnect_failed, reason),
                )
            }
        }
    }

    /**
     * 执行端报来的**网络信息**（`NET_INFO` 事件，握手时发一次）。
     *
     * payload 是**制表符分隔**的：
     * `文件端口 \t 终端端口 \t 设备名 \t 蓝牙地址 \t IP1 [\t IP2 …]`
     * （格式来自 `bshell-android/src/engine.rs` 的 `Message::NetInfo` 分支 ✓）
     *
     * 第 94 轮之前这里是**空的** ✗ —— 也就是"执行端把 IP 报上来了，客户端收下就扔" ✓
     * 现在：把 IP 按设备存进 prefs ✓ —— 连接页设备行右边那一列（第 84 轮加的）
     * 读的就是它 ✓✓ 于是**连过一次之后，列表里就能看到执行端的 IP** ✓
     *
     * ⚠️ 蓝牙链路**不会**给 IP ✗（经典蓝牙里没有这一层 ✓）—— 这正是用户
     * 2026-10-04 提的"扫描时就要拿到 IP"要解决的事 ✓ 这里先把已有的信息用起来 ✓
     */
    override fun onNetInfo(text: String) {
        val parts = text.split("\t")
        if (parts.size < 5) return
        val filePort = parts[0].toIntOrNull() ?: 0
        val termPort = parts[1].toIntOrNull() ?: 0
        val btAddr = parts[3].trim()
        val ips = parts.drop(4).map { it.trim() }.filter { it.isNotEmpty() }
        android.util.Log.i(
            "BshBt",
            "netInfo: filePort=$filePort termPort=$termPort bt=$btAddr ips=$ips",
        )
        // 优先挑一个像局域网地址的（192.168./10./172.16-31.）✓ 实在没有就用第一个 ✓
        val ip = ips.firstOrNull { a ->
            a.startsWith("192.168.") || a.startsWith("10.") ||
                Regex("""^172\.(1[6-9]|2\d|3[01])\.|""").containsMatchIn(a)
        } ?: ips.firstOrNull() ?: return
        main.post {
            if (btAddr.isNotBlank()) saveDeviceIp(btAddr, ip)
            // 记下"最近一次报上来的执行端地址" ✓ 连接页 / 传输页可以拿来显示 ✓
            saveWifiHost(ip)
            if (filePort > 0) saveFilePort(filePort)
            if (termPort > 0) saveWifiPort(termPort)
        }
    }

    override fun onElevateOk(elevate: Int, shell: String) = Unit

    // -----------------------------------------------------------------------
    // 蓝牙文件传输的转发（胶水）
    //
    // **为什么必须在这里转发** ✗：`ShellLink` 只有**一个** listener ✗（就是这个类 ✓）
    // 而蓝牙传输的数据全从 listener 推来 ✓ → 所以蓝牙上传/下载不能像 WiFi 那样自己订阅 ✓
    // （WiFi 是另开 TCP 自己握手 ✓ 所以 `TransferController` 那套能独立存在 ✓
    //   这正是两条传输路结构不同的根源 ✗）
    //
    // 蓝牙上传：只用得到 onFileOk（收尾确认 ✓）+ 自己的 4ms 泵 ✓
    // 蓝牙下载：onFileOk 给总大小 ✓ onFileData 给数据块 ✓ onFileEnd 表示结束 ✓
    // -----------------------------------------------------------------------

    /**
     * 当前在跑的文件事件消费者；没有就是 null。由传输页 / 会话中心在发起时赋值。
     *
     * ★ 2026-10-06 类型从 `BluetoothDownload?` 放宽成 [BtFileSink] ✗（会话/历史功能）：
     * 历史日志回看走的**也是**这条 `FILE_DATA` / `FILE_END` / `FILE_OK` 事件流 ✓
     * （协议里只有一条传输通道 ✓）—— 抽成接口之后两种消费者共用同一个槽 ✓
     * **行为一个字没变** ✓（还是"谁在跑谁收 ✓"）。
     */
    var btDownload: BtFileSink? = null

    /**
     * 蓝牙**列目录**的结果。
     *
     * 格式和 WiFi 文件通道**完全一样**（执行端 Rust 侧 `encode_listing` ✓）：
     * `<路径>\n[D|F]\t<名字>\t<大小>\t<mtime>` × N；出错时整串是 `!<错误>` ✓
     *
     * ⚠️ 这个回调来自**读循环线程** ✗ → 先切回主线程再交出去 ✓
     * （传输页拿到它以后直接改 Compose 状态 ✓）
     */
    var onBtList: ((String) -> Unit)? = null

    override fun onFileList(payload: String) {
        android.util.Log.i("BshBt", "onFileList " + payload.length + " chars: " + payload.take(60))
        main.post { onBtList?.invoke(payload) }
    }

    override fun onFileData(bytes: ByteArray) {
        // ⚠️ **这里在读循环线程上** ✗ —— 所以只转交，不做任何 UI 相关的事 ✓
        // 下载器内部也是"就地写盘 + 只改普通字段" ✓ 不会碰 Compose 状态 ✗
        btDownload?.onData(bytes)
    }

    override fun onFileEnd() {
        btDownload?.onEnd()
    }

    override fun onFileOk(payload: String) {
        android.util.Log.i("BshBt", "onFileOk " + payload.take(80))
        // 总大小（蓝牙下载）与就地复制的结果都走这一条 ✗
        // 原版是靠一个 `copyPending` 布尔去猜归属 ✓ 这里由下载器自己判 `running` ✓
        val dl = btDownload
        if (dl != null && dl.running) {
            dl.onFileOk(payload)
        } else if (copyPending) {
            // ★ 没有下载在跑 → 这条就是**就地复制 / 移动**的收尾 ✓（`path` = 最终落点 ✓）
            copyPending = false
            main.post { onBtCopy?.invoke(payload) }
        }
    }

    /**
     * 蓝牙**就地复制 / 移动**的结果（`FILE_OK` 事件，`path` 是最终落点 ✓）。
     *
     * 传输页在发起时挂上它 ✓ —— 挂之前先看 `copyPending`：
     * 复制失败时执行端回的是 `Failure` ✗ 而不是 `FILE_OK` ✓，
     * 所以 `onFailure` 里也按 `copyPending` 往这里转一份 ✓
     * （否则用户长按复制失败，只有终端页里那行系统消息能看见 ✗ 人却在浏览器页 ✓）
     */
    var onBtCopy: ((String) -> Unit)? = null

    /** 有没有"正在等结果"的复制 / 移动 ✓ —— 见 [onBtCopy] 的注释 ✓ */
    var copyPending = false

    /**
     * 有没有"正在等一个文件读取的结果"（会话/历史那边发起拉取时置 true ✓）。
     *
     * 和 [copyPending] 是同一个套路 ✗：`Failure` 事件本身**不带**"这是哪条请求的结果" ✗
     * 所以只能靠发起方自己标记"我在等什么" ✓。
     */
    var btFilePending = false

    /**
     * 文件读取失败（打不开 / 权限不足 / 路径不存在……）→ 转给发起方 ✓。
     *
     * 不转的话，只读回看要等看门狗（15 秒 ✓）才知道"这个文件根本没有"✗。
     */
    var onBtFileFailure: ((String) -> Unit)? = null

    // -----------------------------------------------------------------------
    // 会话保活（协议 v2）：ShellLink.Listener 那三个新回调
    //
    // 三个都是**默认空实现**的接口方法 ✓（共享侧特意这么定的：原版客户端的
    // `Listener` 实现不用改 ✓）—— 这里覆盖它们，只做一件事：转给会话/历史那一层 ✓。
    //
    // ⚠️ **在读循环线程上** ✗ —— 所以**不切线程** ✓：`ShellLinkSessionApi` 的
    // 三个入口内部自己 `main.post` ✓（和 `onFileData` 交给下载器自己处理一个道理 ✓）。
    // ⚠️ **一个字都不记日志** ✗：`SESSION_INFO` / `SESSION_REPLAY` 里都可能带着
    // 终端内容与路径 ✓（共享侧也是这么写的 ✓）。
    // -----------------------------------------------------------------------

    override fun onSessionInfo(count: Int, text: String) {
        sessionOpPending = false
        onSessionInfoEvent?.invoke(count, text)
    }

    override fun onSessionReplay(sessionId: String, seqStart: Long, bytes: ByteArray) {
        sessionOpPending = false
        onSessionReplayEvent?.invoke(sessionId, seqStart, bytes)
    }

    override fun onSessionGone(sessionId: String) {
        sessionOpPending = false
        onSessionGoneEvent?.invoke(sessionId)
    }

    // -----------------------------------------------------------------------
    // 远端 shell 退出 → 自动重连 + 熔断
    // -----------------------------------------------------------------------

    /**
     * 原版这套参数是调出来的，照抄：
     *   - 连上后活过 10 秒算正常，`rapidExitCount` 清零
     *   - 连续 3 次「刚连上就退出」→ 第 4 次放弃（否则 root 身份但 su 被拒时会
     *     无限重连，界面上看就是疯狂闪烁）
     */
    private fun onRemoteShellExited(gen: Int) {
        if (autoReconnecting) return
        if (grantedMode != MODE_SHELL) return
        // ★ 迟到的 Exit（属于**上一代**会话）→ 只更新状态行，一个字都不写进终端 ✗
        //
        // 第 123 轮修的就是这一条 ✓：新会话的提示符已经画在屏幕上了 ✓
        // 这时再补一句「远端 shell 已退出，正在重连…」，它会**接在提示符后面** ✗
        // （看起来就像"这句话没有单独换行"✓ 其实是写晚了 ✓）
        // 迟到的 Exit 也不该再去 `close()` ✗ —— 那会掐断刚建好的新会话 ✗
        if (gen != handshakeGen) {
            statusText = appContext.getString(R.string.remote_exit_reconnect)
            return
        }
        val current = link ?: return

        // ═══════════════════════════════════════════════════════════════════
        // ★★ 保活会话（协议 v2）：**这里绝不能拆连接** ✗✗
        //    —— 2026-10-06 真机事故（连上同一秒就断、五圈之后熔断、用户再也连不上）
        //
        // 事故现场（执行端日志）：`negotiated protocol v2: session keep-alive is on`
        //   `session 0436... registered; 5 live session(s)`
        //   `detached (keep-alive): session 0436... still running, 0 byte(s) recorded`
        // 也就是说：**执行端从来没让解释器退出** ✓ 会话一直在表里 ✓ 而客户端在
        //   「远端解释器反复退出（5 次），已停止自动重连」那里锁死了 ✗。
        //
        // 为什么旧逻辑在这儿是错的 ✗：保活之后「收到一条 Exit」与「这条连接要拆」
        //   是**两件事** ✗ —— 连接自己那条会话由执行端养着 ✓（断开 ≠ 它结束 ✓）。
        //   旧逻辑却 `close()` + 重连 ✓ ⇒ 每一次重连都再走一遍自动附回 ✓
        //   而本机记的那个 id 已经被执行端清掉（`no live session <id>` ✗）⇒
        //   附回失败 ⇒ 连接上没有任何可读的主端 ⇒ 又一条 Exit ⇒ 循环 ✓ 五圈熔断 ✗。
        //   （执行端那边"附回失败 ⇒ 读线程无主端可读 ⇒ 立刻回一条 Exit(code=-1)"
        //     这条路径我核过 `bshell-core/src/session.rs` 的 pty 读线程 ✓ —— 已上报 ✓）
        //
        // 熔断（[rapidExitCount]）在保活下**同样不该生效** ✗：它防的是 v1 时代
        //   「身份不对 ⇒ 解释器一起来就死 ⇒ 无限重连」✓；保活场景下重连**不丢会话** ✓
        //   而且熔断会把用户**永久**锁在外面 ✗（真机就是这么锁死的 ✗）。
        //
        // 所以保活下只做三件事：把**本机记的那个会话**作废 ✓ 如实说一句 ✓ 连接别动 ✓。
        // 想重连用户点顶栏那颗按钮就行 ✓（也不自动重连 ⇒ 不会再有连断循环 ✓）
        // ═══════════════════════════════════════════════════════════════════
        if (keepAliveOn()) {
            rapidExitCount = 0
            statusText = appContext.getString(R.string.session_ended_keepalive)
            // ⚠️ 用 [appendSystem] 而不是 `appendLocal` ✗：这条连接可能还在跟着**另一条**
            //   活着的会话（Exit 是**哪条**会话的，事件里没带 id ✓ 分不清 ✓），
            //   往远端屏幕上插字会污染它 ✗。shell + connected 时 appendSystem 只更新
            //   状态行 + 冒一句 toast ✓ 正好 ✓。
            appendSystem(appContext.getString(R.string.session_ended_keepalive))
            onInterpreterExited?.invoke()
            return
        }

        val aliveMs = SystemClock.elapsedRealtime() - connectedAtMs
        rapidExitCount = if (aliveMs < RAPID_EXIT_WINDOW_MS) rapidExitCount + 1 else 0

        if (rapidExitCount > MAX_RAPID_EXITS) {
            statusText = appContext.getString(R.string.remote_exit_give_up, rapidExitCount)
            appendLocal(appContext.getString(R.string.remote_exit_give_up, rapidExitCount) + "\n")
            current.close()
            return
        }

        autoReconnecting = true
        statusText = appContext.getString(R.string.remote_exit_reconnect)
        // 远端 shell 已经死了，屏幕上不会再有它的输出，这句写进去不会重叠。
        // **必须带换行**：不带的话新解释器的提示符会接在同一行上（实测过）。
        appendLocal(appContext.getString(R.string.remote_exit_reconnect) + "\n")
        current.close()
        link = null
        main.postDelayed({
            // 状态栏交给连接流程自己写：在这里写「已自动重连」会在重连失败时撒谎。
            reconnect()
            autoReconnecting = false
        }, RECONNECT_DELAY_MS)
    }

    // -----------------------------------------------------------------------
    // 握手表单的解析（原版的 key=value 行）
    // -----------------------------------------------------------------------

    private fun parseHandshake(summary: String): Map<String, String> =
        summary.lineSequence()
            .mapNotNull { line ->
                val at = line.indexOf('=')
                if (at <= 0) null else line.substring(0, at).trim() to line.substring(at + 1).trim()
            }
            .toMap()

    /**
     * 从 `"bsh-androidd 1.43.9"` 里取版本号。
     *
     * 认不出来就返回 null，让上层写「服务端」三个字 —— **宁可写「服务端」也不要
     * 写半截名字**，那会让人以为版本号真长那样。
     */
    private fun versionOnly(server: String?): String? {
        if (server.isNullOrBlank()) return null
        return Regex("""v?\d+(\.\d+)*""").find(server)?.value?.removePrefix("v")
    }

    /**
     * 环境横幅 —— **纯本地注入** ✓（2026-10-06 真机缺陷第五次的根治）。
     *
     * 以前是让远端执行 `printf '\033[2J\033[H'; echo …; set +o emacs` ✓ ——
     * 那条命令有三个代价 ✗：
     *   1. **会清屏** ✗：而"附回旧会话"时执行端刚把断线期间的输出回放下来 ✓
     *      这条命令的输出晚到一步就把整屏回放擦掉 ✓（真机连查两轮：833 / 1152 字节的
     *      tick 全被擦掉，屏幕上只剩 banner 与提示符 ✓）
     *   2. **会写进用户的会话日志** ✗（附回旧会话时，横幅那几个字节落在人家会话里 ✓）
     *   3. 需要一套"扣住 / 放行 / 取消 / 2 秒兜底"的闸门 ✗ —— 而真机上它没挡住 ✓
     *      （第五次缺陷：闸门在，横幅照样出现 ✓）
     *
     * 现在只做两件事 ✓：
     *   ① 远端**只发一条**关掉行编辑器的命令（`set +o emacs` ✓ 没有清屏、没有文字 ✓）——
     *      它治的是"长命令回显花屏"（第 66–67 轮的实测 ✓ 见 [loadKeepLineEditor] ✓）✓
     *   ② 横幅文字**本地**画进仿真器（[appendLocal] ✓）+ 一次**本地**清屏（[MiuixTerminal.resetEmulator] ✓）
     *      —— 本地清屏只动我们自己的屏幕 ✓ 不碰远端 ✓ 不会擦掉任何回放 ✓✓
     *
     * 由此：闸门、2 秒兜底、cancelBanner 全删 ✓ 代码更少、时序上也不可能再擦回放 ✓。
     * 附回旧会话时横幅会被回放自己的"第一块清屏"顺手擦掉 ✓（本地清屏 ✓ 无害 ✓），
     * 用户看到的就是那段 tick ✓ —— 正是验收要的 ✓。
     */
    private fun printBanner(summary: String) {
        val current = link ?: return
        val fields = parseHandshake(summary)
        val server = versionOnly(fields["server"]) ?: appContext.getString(R.string.server_unknown)
        // 两个模板的占位符个数是固定的（查过 strings.xml）：
        //   term_banner_link   = [bshell] 已连接：%1$s　服务端 %2$s   → 2 个
        //   miuix_banner_env   = %1$s · %2$s · 身份 %3$s              → 3 个
        //
        // ★ 第 4 个（**工作目录**）第 124 轮去掉了 ✓（用户要求 ✓）：
        //   它已经回到提示符里了（`<主机>:<当前目录> $` ✓ 见执行端
        //   `write_rish_env_script` 补 mkshrc 那一段 ✓），
        //   再在横幅里重复一遍只会把这一行拉到 140 字符 → 56 列上**必然折行** ✗
        //   （用户截图圈的就是那段折行 ✓）
        val lines = listOf(
            appContext.getString(R.string.term_banner_link, linkLabel.ifBlank { "?" }, server),
            appContext.getString(
                R.string.miuix_banner_env,
                fields["os"] ?: "?",
                fields["shell"] ?: "?",
                appContext.getString(R.string.elevate_short_none),
            ),
        )
        // ① 远端：**只**关行编辑器（不带清屏、不带文字 ✓）
        //
        // 第 66–67 轮实测：安卓自带的 mksh 行编辑器（emacs 模式）**自己画行**，
        // 行宽超过一屏时用 `\r` + 空格 + `<` + 一串 `\b` 做横向滚动重画 ✓
        // 那些序列依赖它自己对屏幕的假设，本机画出来就是"半截 + 重复"的碎片 ✗
        // （原始字节见 docs/miuix-progress.md §11 ✓）。
        // 关掉编辑器之后回显交给**行规程**（`n_tty`）✓ 列计数与本地完全一致 ✓
        // 代价：提示符上按 ↑/↓ 调历史失效 ✗（`history` 仍然可用 ✓）
        // 所以给了开关（设置页 →「保留下命令行历史键」）✓ 默认关 ✓
        // 想临时换回来：在终端里敲 `set -o emacs` ✓
        if (!loadKeepLineEditor()) {
            current.sendRaw("set +o emacs\r".toByteArray(Charsets.UTF_8))
            bannerLog("remote=line-editor (no clear, no text)")
        } else {
            bannerLog("remote=none (keep line editor)")
        }
        // ② 本地画横幅 ✓ —— 但**只在屏幕还是空的时候才清屏** ✗（见下 ✓）
        val view = terminal
        if (view == null) {
            // 视图还没挂上（用户在别的页签点的连接 ✓）⇒ 攒着，视图挂上来时补画 ✓
            pendingLocalText = lines.joinToString("\r\n")
            bannerLog("local=stashed")
            return
        }
        // ★★ 只在屏幕还是空的时候才清屏 ✗（2026-10-06 真机缺陷第六次 ✓）★★
        //
        // 为什么不能无条件清 ✗：真机时间线（1.44.5）——
        //   t=761  回放 1199 字节被**补喂**进仿真器（终端页刚挂上那条路 ✓）
        //   t=825  横幅无条件 `resetEmulator()` ⇒ **把刚补喂的整屏 tick 擦掉** ✗
        //   t=849+ 之后两块回放都是 `clear=skip`（"第一块"已经被补喂那一步用掉了 ✗）
        //   ⇒ 没有任何步骤把它画回来，屏幕上只剩横幅加上末尾那 61 字节 ✗
        //
        // 现在的判据（[MiuixTerminal.screenHasContent] ✓）：从上次清屏到现在
        // **一个字节都没喂过** 才清 ✓ —— 那正是"远端还什么都没发"的空屏时刻 ✓
        // 清这一次的作用是擦掉行编辑器在 `set +o emacs` 生效前画下的碎字 ✓（纯观感 ✓）；
        // 屏幕上已经有东西（回放 / 输出 ✓）就**只追加、绝不清** ✓ 回放因此不可能被擦 ✓
        //
        // ③ 折行**我们自己按列数折** ✗（2026-10-06 真机观感 ✓）——
        //    一是**必须用 `\r\n`**：裸 `\n` 只往下走一行、**不回列** ✗，于是第二行
        //    从第一行末尾那一列接着写 ⇒ 真机截图里第二行只剩 4 列 ⇒
        //    "android/aarch64" 被折成 `andr` + `oid/aarch64 …`，看着像两行 ✓（根因就是它 ✓）
        //    二是**按终端列数预先折好** ✓ 否则终端会在列边界上硬折 ✓ 一个词被拦腰截断 ✓
        //    （中文字符占两列 ✓ 所以按显示宽度算，不按字符数 ✓）
        val cols = view.terminalCols().coerceAtLeast(MIN_BANNER_COLS)
        val wrapped = wrapForTerminal(lines, cols)
        val body = wrapped.joinToString("\r\n")
        if (view.screenHasContent()) {
            appendLocal(body)
            bannerLog("local=appended lines=${wrapped.size} cols=$cols (screen has content, no clear)")
        } else {
            view.resetEmulator()
            appendLocal(body)
            bannerLog("local=injected lines=${wrapped.size} cols=$cols (screen was empty, cleared)")
        }
    }

    /**
     * 按终端列数把横幅折好（中文字符按两列算 ✓）。
     *
     * 规则：优先折在空格处 ✓；一个词本身比整屏还宽才硬切 ✓
     * （硬切是最后一次手段 —— 至少不会出现"第二行只剩四列"那种假换行 ✓）。
     */
    private fun wrapForTerminal(lines: List<String>, cols: Int): List<String> {
        val out = ArrayList<String>()
        for (line in lines) {
            if (displayWidth(line) <= cols) {
                out += line
                continue
            }
            var rest = line
            while (displayWidth(rest) > cols) {
                // 从"能放下的最后一个显示列"往前找空格
                var cut = -1
                var width = 0
                for (i in rest.indices) {
                    val w = charWidth(rest[i])
                    if (width + w > cols) break
                    if (rest[i] == ' ') cut = i
                    width += w
                }
                if (cut <= 0) {
                    // 没有空格可折 ⇒ 按宽度硬切
                    var hard = 0
                    var w2 = 0
                    for (i in rest.indices) {
                        val w = charWidth(rest[i])
                        if (w2 + w > cols) break
                        w2 += w
                        hard = i + 1
                    }
                    cut = if (hard > 0) hard else 1
                }
                out += rest.substring(0, cut).trimEnd()
                rest = rest.substring(cut).trimStart()
            }
            if (rest.isNotEmpty()) out += rest
        }
        return out
    }

    /** 一行文字的显示宽度（东亚宽字符算 2 ✓ 与终端的列计数一致 ✓）。 */
    private fun displayWidth(s: String): Int {
        var w = 0
        for (c in s) w += charWidth(c)
        return w
    }

    /** 单个字符占几列（够用的近似：CJK / 全角算 2 ✓ 其余算 1 ✓）。 */
    private fun charWidth(c: Char): Int {
        val code = c.code
        val wide = code in 0x1100..0x115F ||      // 韩文字母
            code in 0x2E80..0x303E ||             // CJK 部首 / 标点
            code in 0x3041..0x33FF ||             // 假名 / CJK 兼容
            code in 0x3400..0x4DBF ||             // CJK 扩展 A
            code in 0x4E00..0x9FFF ||             // CJK 基本区
            code in 0xA000..0xA4CF ||             // 彝文
            code in 0xAC00..0xD7A3 ||             // 韩文音节
            code in 0xF900..0xFAFF ||             // CJK 兼容表意
            code in 0xFE30..0xFE6F ||             // CJK 兼容形式
            code in 0xFF00..0xFF60 ||             // 全角
            code in 0xFFE0..0xFFE6
        return if (wide) 2 else 1
    }

    /** 横幅与认领链的一次性诊断（[BANNER_DIAG] 关着时是空操作 ✓）。 */
    private fun bannerLog(message: String) {
        if (!BANNER_DIAG) return
        android.util.Log.i(BANNER_TAG, "BSH_ADOPT stage=banner t=${System.currentTimeMillis()} $message")
    }

    // 这里原来还有一个通用的 `diagLog()` ✗ —— 唯一的用处是打"协议错误 / UNAUTHORIZED
    // 归属给谁"那一行 ✓ 现在那一行由接线方（`ShellLinkSessionApi.claimProtocolError`）
    // 来打 ✓ —— 只有它知道归属到了哪条操作 ✓ 也就只有它能同时写出 op 与 claimed ✓。

    // 原来这里还有一个 `shellQuote()`（单引号包裹 + 转义）✗ —— 它是给"把横幅拼成远端命令"
    // 那条路防命令注入用的 ✓ 横幅改成纯本地注入之后**没有远端命令可拼了** ✓ 所以删掉 ✓
    // （留着一个没人用的转义函数，只会让后来人以为还有哪条路在拼命令行 ✗）

    companion object {
        /** 协议里的会话模式。与 Rust 侧 `bsh-proto` 的取值一致（0=exec，1=shell）。 */
        const val MODE_EXEC = 0
        const val MODE_SHELL = 1

        /** 协议错误码：鉴权失败。 */
        private const val ERROR_UNAUTHORIZED = 2

        /**
         * 保活（`SESSION_*`）需要的协议版本。
         *
         * = `bshell_proto::KEEPALIVE_PROTOCOL_VERSION`（v2 ✓）。`ShellLinkSessionApi`
         * 里也有一份同样的常量 ✓（那边判"能不能看会话"、这边判"要不要拆连接" ✓）——
         * 协议侧再抬这个数时**两处都要改** ✓。
         */
        private const val KEEPALIVE_PROTOCOL_VERSION = 2

        private const val PREFS_NAME = "bsh-miuix"
        private const val KEY_TEXT_SIZE_PX = "terminal_text_size_px"
        private const val KEY_WIFI_HOST = "wifi_host"
        private const val KEY_WIFI_PORT = "wifi_port"
        private const val KEY_FILE_PORT = "file_port"
        private const val KEY_TOKEN = "token"
        private const val KEY_CODEX_PROJECT_DIR = "codex_project_dir"
        private const val KEY_TRANSPORT = "transport"
        private const val KEY_ELEVATE = "elevate"
        /** 会话/历史（2026-10-06）：重连自动附回 + 上次附着的会话 id。 */
        private const val KEY_AUTO_ATTACH_SESSION = "auto_attach_session"
        private const val KEY_LAST_SESSION_ID = "last_session_id"
        /** 附着令牌：只落盘，不打印、不显示（见 saveAttachToken 的注释 ✓）。 */
        private const val KEY_ATTACH_TOKEN = "attach_token"
        /** 上次那条会话**自己的**令牌（和 last_session_id 配对 ✓ 见 saveLastSession ✓）。 */
        private const val KEY_LAST_SESSION_TOKEN = "last_session_token"
        /** 本次连接自己的自动会话（协议 `own = 1` 那条 ✓ 见 saveOwnSessionId ✓）。 */
        private const val KEY_OWN_SESSION_ID = "own_session_id"
        private const val KEY_OWN_SESSION_TOKEN = "own_session_token"
        /** 会话 id → 令牌的小字典（见 saveSessionToken ✓）。 */
        private const val KEY_SESSION_TOKENS = "session_tokens"
        /** 会话 id → 用户起的名称（纯本地 ✓ 见 saveSessionName ✓）。 */
        private const val KEY_SESSION_NAMES = "session_names"
        /** 最多留几条名称（超了淘汰最早写进去的那条 ✓）。 */
        private const val SESSION_NAME_CAP = 64
        /** 名称最长几个字符（用户 2026-10-06 要求 1..24 ✓ 按字符算 ✓）。 */
        const val SESSION_NAME_MAX = 24
        /** 字典最多留几对（超了淘汰最早的 ✓）。 */
        private const val SESSION_TOKEN_CAP = 32
        private const val KEY_SHELL_DEFAULT = "shell_default"
        private const val KEY_ALLOW_EMPTY_TOKEN = "allow_empty_token"
        private const val KEY_HIDE_AUDIO = "hide_audio"
        private const val KEY_HIDE_UNNAMED = "hide_unnamed"
        private const val KEY_XFER_CHANNEL = "xfer_channel"
        private const val KEY_KEEP_EDITOR = "keep_line_editor"
        private const val KEY_TIMEOUT_DEFAULT = "timeout_default"
        private const val KEY_REMOTE_PATH = "remote_path"
        private const val KEY_LAST_BROWSE = "last_browse"
        private const val KEY_THREADS = "threads"
        private const val KEY_DEVICE_ADDR = "device_addr"
        private const val KEY_DEVICE_NAME = "device_name"
        /** 设备 IP 的键前缀：`ip_<蓝牙地址>` ✓（动态键，见 saveDeviceIp ✓） */
        private const val KEY_DEVICE_IP_PREFIX = "ip_"

        /** 上一次界面真实报上来的终端行列（连接时视图可能还没组合，见 [lastCols]）。 */
        private const val KEY_LAST_COLS = "last_cols"
        private const val KEY_LAST_ROWS = "last_rows"

        private const val RECONNECT_DELAY_MS = 400L

        /**
         * 横幅链的一次性诊断（与 `SessionCenter.ADOPT_DIAG` 同一个 tag、同一套开关语义 ✓）。
         *
         * 打开后每打一次横幅会有一行：
         * `BSH_ADOPT stage=banner t=<毫秒时间戳> remote=... local=... cols=<列数> lines=<行数>` ✓
         * 靠它定死过"横幅清屏擦掉回放"那条真机缺陷 ✓ ——
         * 时间线是 `t=761 回放 1199 字节被补喂 → t=825 横幅无条件清屏把它擦掉 →
         * t=849 之后两块回放全是 clear=skip（第一块已经被补喂那一步用掉了）`，
         * 于是没有任何步骤把回放画回来，屏幕上只剩横幅与末尾那几十字节 ✓。
         * 修法：屏幕为空才清屏（[MiuixTerminal.screenHasContent] ✓），有内容就只追加 ✓。
         *
         * ⚠️ **2026-10-06 验收通过后已置 false** ✗ ——
         * 与 `SessionCenter.ADOPT_DIAG` **两处一起**才是完整开关 ✓ 以后再排障一起改成 true ✓。
         */
        const val BANNER_DIAG = false
        const val BANNER_TAG = "BshAdopt"

        /** 折横幅时最少按多少列算（终端还没量出尺寸时的兜底 ✓ 免得折成一条竖线 ✓）。 */
        private const val MIN_BANNER_COLS = 20

        private const val RAPID_EXIT_WINDOW_MS = 10_000L
        private const val MAX_RAPID_EXITS = 3
    }
}

private const val RESIZE_DEBOUNCE_MS = 250L

private const val PENDING_OUT_LIMIT = 256 * 1024
