package com.bshell.sender.miuix.session

import android.content.Context
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.bshell.sender.R
import com.bshell.sender.miuix.term.MiuixTerminal
import java.io.File
import java.text.DateFormat
import java.util.Date

/**
 * 会话 / 历史的客户端状态机（覆盖层背后那一层）。★ 2026-10-06
 *
 * 三块职责：
 * 1. 在线会话：对着 [SessionApi]（= Rust 协议侧那道门）列出 / 附着 / 结束 / 清理日志；
 *    协议侧没接上时如实说明，不假装成功。
 * 2. 历史输出（只读）：走现成的文件通道分块拉执行端的日志文件 ——
 *    这一块今天就能用，不依赖任何新协议。
 * 3. 自动附回：每次握手成功（含自动重连）按设置附回上次那个会话。
 *
 * 为什么它能拿到终端对象：[TerminalSession.terminal] 是外壳层单例里那一个
 * （`MainShell` 持有会话），回放必须落到同一个仿真器上，否则用户切回终端页
 * 看到的还是旧内容。
 *
 * 线程：[SessionApi.Listener] 的回调可能来自读循环线程，所以本类一律先 `main.post`
 * （和 `TerminalSession` 的规矩一致）。文件通道那条路（[SessionLogPuller]）
 * 自己已经在主线程回调。
 *
 * 生命期：在 `MainShell` 里 `remember { SessionCenter(...) }`，和 `TerminalSession` 同寿。
 * 所以"覆盖层开着"这个状态跨页签有效（`HorizontalPager` 会把离开的页丢掉，
 * 状态放在页里就会跟着没）。
 */
class SessionCenter(
    private val appContext: Context,
    private val shell: TerminalSession,
    private val api: SessionApi = UnavailableSessionApi,
) : SessionApi.Listener {

    private val main = Handler(Looper.getMainLooper())

    // -----------------------------------------------------------------------
    // 覆盖层
    // -----------------------------------------------------------------------

    /** 会话/历史覆盖层是不是开着（`TerminalPage` 读它决定整页让位）。 */
    var overlayOpen by mutableStateOf(false)
        private set

    /**
     * 覆盖层里当前看的是哪一块（[TAB_LIVE] / [TAB_HISTORY]）。
     *
     * 状态放在这里而不是界面里：点会话行那颗「看历史」要顺手切到历史页签，
     * 而"点按钮"和"画页签"在两个不同的 composable 里（放在界面里就得往上抬一层）。
     */
    var overlayTab by mutableIntStateOf(TAB_LIVE)
        private set

    fun selectOverlayTab(tab: Int) {
        overlayTab = tab
    }

    /**
     * 打开覆盖层（键区第 3 排那颗「会话」键）。
     *
     * 顺手暂停"强制拉回提示符"（[MiuixTerminal.promptClampPaused]）—— 那是修
     * "路径消失"的产物，不能删；但覆盖层里用户正是在看历史，每一拍都被拽回
     * 提示符就没法看了。关掉覆盖层立刻恢复原行为。
     *
     * ⚠️ 名字不能叫 `setOverlayOpen`：`var overlayOpen` 的属性 setter 生成的
     * JVM 签名就是 `setOverlayOpen(Z)V`，会撞（实测报 `Platform declaration clash`）。
     */
    fun openOverlay() = applyOverlay(true)

    /** 关掉覆盖层（标题栏那颗「关闭」/ 返回键），并恢复既有的提示符对齐行为。 */
    fun closeOverlay() = applyOverlay(false)

    private fun applyOverlay(open: Boolean) {
        overlayOpen = open
        shell.terminal?.promptClampPaused = open
        refreshApiAvailable()
        if (open) {
            // 顺手收掉终端的焦点/输入法：覆盖层是整页换掉的，键盘要是不收，
            // 它会盖住覆盖层下半截（用户第一眼看到的是"界面没出来"）。
            shell.terminal?.clearFocus()
            refreshSessions()
        } else {
            // 关掉时别留着半截的拉取：对端可能还在发块（丢掉即可，不关连接）
            historyStop()
        }
    }

    /**
     * 终端视图刚挂上来（或复用了旧的那一个）时由 `TerminalPage` 调一次。
     *
     * 两件事：
     * 1. 把"暂停拉回提示符"补上（覆盖层开着的时候重建视图）；
     * 2. 把攒着的回放喂进去 —— 用户在连接页点连接、自动附回立刻成功时，
     *    终端页可能还没组合过（`shell.terminal == null`），那时回放只能先存着。
     */
    fun onTerminalAttached(terminal: MiuixTerminal) {
        terminal.promptClampPaused = overlayOpen
        if (pendingReplay.isNotEmpty()) {
            terminal.resetEmulator()
            for (chunk in pendingReplay) {
                terminal.appendRemoteBytes(chunk)
                replayFedTotal += chunk.size
            }
            pendingReplay.clear()
        }
    }

    /**
     * 链路状态变化（`TerminalPage` 已经在盯 `session.connected`，顺手转一份过来）。
     *
     * 断开时：附着已经不存在了 —— 不能还显示"当前附着 x"（那会骗用户）。
     * 但 [currentId] 要留着：自动重连之后就是靠它附回去的。
     *
     * ⚠️ 只有"真的连过又断了"才提示 —— 界面第一次组合时 `connected` 本来就是 false，
     * 那时候说"附着失效了"是假消息（踩过）。
     */
    fun onConnectionChanged(connected: Boolean) {
        // 链路状态一变，"能不能看会话"就跟着变（`available` 里的 `link.connected`）
        refreshApiAvailable()
        if (connected) {
            wasConnected = true
            return
        }
        val lostAttachment = wasConnected && currentId.isNotEmpty()
        wasConnected = false
        attachBusy = false
        // ★ 2026-10-06（用户定的口径 ✓）：刚发完 `SESSION_NEW`、**一个字节的应答都没收到**、
        //   连接就 EOF 了 ⇒ 这几乎一定是"这台执行端不认识新建会话那条消息"：
        //   对端解码器遇到未知 kind 会**直接断开** ✓ 于是我们看到的不是一句错误、而是 EOF ✓。
        //   ⚠️ **只在这一种组合下**翻译成"不支持新建会话" ✗ ——
        //   早就断了的、或者已经收到过别的东西的 EOF，一律保持原来的措辞 ✓
        //   （否则会把网络问题误报成版本问题 ✓）。
        if (newPending && !newAnyReply && reqSeqAtNew == (shell.currentLink()?.receivedSeq ?: 0L)) {
            newPending = false
            newBusy = false
            main.removeCallbacks(newWatchdog)
            newError = appContext.getString(R.string.sess_new_unsupported)
            adoptLog("stage=new eof-no-reply ⇒ unsupported")
        }
        // 断开 ⇒ 认领 / 自愈流程一并作废（下次握手重来）
        main.removeCallbacks(adoptWatchdog)
        adoptWalking = false
        healWalking = false
        healDeadHome = ""
        // 这条链路上不会再有结果回来了 ⇒ 把"在飞的操作"清零 ✓
        // （不清的话，上一代那条 attach 会一直"在飞"⇒ 后面某次失败会被贴成"附着失败" ✗）
        runCatching { api.resetInFlight() }
        handshakeListPending = false
        adoptCandidates = emptyList()
        adoptIndex = 0
        historyStop()
        if (lostAttachment) {
            listNotice = appContext.getString(R.string.sess_attach_lost)
        }
    }

    // -----------------------------------------------------------------------
    // 在线会话
    // -----------------------------------------------------------------------

    var sessions by mutableStateOf<List<SessionInfo>>(emptyList())
        private set
    var listBusy by mutableStateOf(false)
        private set
    var listError by mutableStateOf<String?>(null)
        private set
    var listNotice by mutableStateOf<String?>(null)
        private set

    /** 当前附着的会话 id（空 = 没附着）。跨重启保留（自动附回要用）。 */
    var currentId by mutableStateOf("")
        private set

    /** 本机保存的自定义名称。执行端有共享名称时优先显示共享名称。 */
    private var sessionNames by mutableStateOf(shell.sessionNames())

    /** 自定义名称，供改名输入框使用。 */
    fun nameOf(id: String): String {
        val fromServer = sessions.firstOrNull { it.id == id }?.name.orEmpty()
        if (fromServer.isNotBlank()) return fromServer
        return sessionNames[id] ?: ""
    }

    fun titleOf(id: String): String {
        val name = nameOf(id)
        if (name.isNotEmpty()) return name
        val createdAt = sessions.firstOrNull { it.id == id }?.createdAtMs ?: 0L
        if (createdAt <= 0L) return appContext.getString(R.string.sess_default_title)
        val time = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.MEDIUM)
            .format(Date(createdAt))
        return appContext.getString(R.string.sess_default_title_dated, time)
    }

    /**
     * 这个名字是不是**执行端给的**（true = 两台设备都看得到 ✓ false = 只在本机 ✓）。
     *
     * 界面拿它显示一个「本机」小标记 ✗ —— 用户必须一眼看出"对方看不到这个名字" ✓
     * 那正是这次改造要消灭的误解 ✓。
     */
    fun nameIsShared(id: String): Boolean =
        sessions.firstOrNull { it.id == id }?.name?.isNotBlank() == true

    /**
     * 改名 ✓（空串 = 清除名字、界面回到默认名称 ✓）。
     *
     * **先走协议** ✗（2026-10-06 改造的重点 ✓）：只写本地的话两台设备看到的名字不一样 ✓
     * 而用户要的正是"换设备也能看到" ✓。三种结果：
     *   * `QUEUED` ⇒ 应答那条 `SESSION_INFO` 会把新名字带回来 ✓ 列表以它为准刷新 ✓；
     *     我**同时镜像一份到本地表** ✓ —— 它是老执行端时的兜底 ✓ 而显示时协议名优先 ✓
     *     所以镜像**不会**盖住别人在另一台设备上改的名字 ✓
     *   * `NOT_SUPPORTED` ⇒ **退回本地改名** ✓ 并且**如实说明"名字只存在本机"** ✓
     *   * `FAILED` ⇒ 同样退回本地改名 ✓ 提示同一句 ✓（对用户是同一个事实：对方看不到 ✓）
     *
     * ⚠️ 全程**不发任何会话操作** ✗ —— 不 attach / detach / kill ✓（用户判据第 5 条 ✓）。
     */
    fun rename(id: String, name: String) {
        if (id.isBlank()) return
        val clean = shell.sanitizeSessionName(name)
        // 本地表与协议**同一个值**（清空就两边都清 ✓ —— 否则本地旧别名会在兜底时复活 ✗）
        shell.saveSessionName(id, name)
        sessionNames = shell.sessionNames()
        val result = if (api.available && shell.connected) {
            runCatching { api.renameSession(id, clean) }.getOrDefault(SessionApi.RenameResult.FAILED)
        } else {
            SessionApi.RenameResult.NOT_SUPPORTED
        }
        adoptLog(
            "stage=rename id=${shortId(id)} name=${if (clean.isEmpty()) "cleared" else "set"} " +
                "proto=$result rows=${shell.sessionNameCount()}",
        )
        listNotice = if (result == SessionApi.RenameResult.QUEUED && clean.isNotEmpty()) {
            appContext.getString(R.string.sess_rename_sent, clean)
        } else if (clean.isEmpty()) {
            appContext.getString(R.string.sess_rename_local_cleared)
        } else {
            appContext.getString(R.string.sess_rename_local_only, clean)
        }
    }

    /** 正在等 `SESSION_REPLAY` / `SESSION_INFO`（界面据此显示"正在附着…"）。 */
    var attachBusy by mutableStateOf(false)
        private set

    /** 待确认的"结束会话"目标 id（界面弹一次确认；结束是不可逆的）。 */
    var pendingKill by mutableStateOf<String?>(null)
        private set

    /** 待确认的"清理日志"目标 id。 */
    var pendingClear by mutableStateOf<String?>(null)
        private set

    /**
     * 协议侧现在到底能不能用会话保活（Compose 状态）。
     *
     * 不是 `get() = api.available` 那种写法：那样界面不会因为"刚插上链路"而重组，
     * 于是"协议侧还没接上"那句说明会一直挂在那儿。所以在这里镜像一份，
     * 由 [refreshApiAvailable]（开覆盖层 / 握手 / 链路变化时）刷新。
     */
    var apiAvailable by mutableStateOf(api.available)
        private set

    private fun refreshApiAvailable() {
        apiAvailable = api.available
    }

    /** 设置页那个开关（重连后自动附回上次会话，默认开）。 */
    val autoAttachOn: Boolean get() = shell.loadAutoAttachSession()

    init {
        api.setListener(this)
        // 挂上会话层回调（都在主线程，见 `TerminalSession` 里对应字段的注释）：
        //   * `onHandshakeDone` —— 每次握手成功 ⇒ 自动附回的时机；
        //   * `onInterpreterExited` —— 保活连接上真收到 `Exit`（连接没被拆）⇒
        //     把本机记的那个会话作废，不然下次重连还要拿一个死 id 去撞附回。
        shell.onHandshakeDone = { onHandshake() }
        shell.onInterpreterExited = { onInterpreterExited() }
    }

    /**
     * 保活连接上"解释器结束了"（真收到 `Exit` 事件，连接留着的）。
     *
     * 做一件事：把本机记的那个会话彻底作废（内存 + 存盘）。
     * 保活的连接自己那条会话由执行端养着 —— 但我们附着的那个已经没了，
     * 所以 `last_session_id` 留着只会让每一次重连都白撞一次附回（真机事故的放大器）。
     */
    private fun onInterpreterExited() {
        val dead = currentId
        currentId = ""
        replayStarted = false
        pendingReplay.clear()
        attachBusy = false
        // 这一对一起清：只清 id 不清令牌的话，下次握手会把一份没用的令牌
        // 导进引擎（虽然随后认领新会话时会用回本次连接那份，但不留垃圾更干净）。
        shell.saveLastSession("", "")
        if (dead.isNotEmpty()) {
            listNotice = appContext.getString(R.string.sess_gone, titleOf(dead))
        }
    }

    /** 拉一次会话列表。协议侧没接上 / 没连上时只留一句说明（不转圈）。 */
    fun refreshSessions() {
        refreshApiAvailable()
        if (!api.available) {
            listBusy = false
            listError = null
            listNotice = appContext.getString(R.string.sess_unavailable)
            sessions = emptyList()
            return
        }
        if (!shell.connected) {
            listBusy = false
            sessions = emptyList()
            listError = null
            listNotice = appContext.getString(R.string.sess_need_link)
            return
        }
        listBusy = true
        listError = null
        listNotice = null
        main.removeCallbacks(listWatchdog)
        main.postDelayed(listWatchdog, LIST_TIMEOUT_MS)
        if (!runCatching { api.listSessions() }.getOrDefault(false)) {
            main.removeCallbacks(listWatchdog)
            listBusy = false
            listError = appContext.getString(R.string.sess_request_failed)
        }
    }

    /**
     * 附着到某个会话（[SessionInfo] 那一行的「附着」，以及自动附回）。
     *
     * @return 请求排进发送队列了没有（认领流程要靠它决定"要不要换下一个候选"）。
     *
     * 附着会重建终端画面，所以从日志起点回放。
     */
    fun attach(id: String) {
        attachInternal(id, auto = false)
    }

    private fun attachInternal(id: String, auto: Boolean): Boolean {
        if (id.isBlank()) return false
        if (!api.available) {
            if (!auto) listError = appContext.getString(R.string.sess_unavailable_short)
            return false
        }
        if (!shell.connected) {
            if (!auto) listError = appContext.getString(R.string.sess_need_link)
            return false
        }
        // 令牌要按目标会话选，不能一律用本次连接那份。
        // 2026-10-06 真机缺陷：点旧会话附着 ⇒ 执行端
        // `rejected a bad attach token (32 byte(s) presented)`。
        // 执行端的令牌是每次握手按连接生成的，而校验比的是那条会话自己的令牌
        // （= 创建它的那次连接的令牌）。所以：
        //   * 目标是"本机记着的那条会话" ⇒ 用它自己那份（[TerminalSession.loadSessionToken]）；
        //   * 其它（本次连接新建的那条 / 别人的会话）⇒ 用本次连接的令牌。
        // 引擎只有一个令牌槽位，所以每次 `SESSION_ATTACH` 之前重新导入一次。
        val connToken = shell.loadAttachToken()
        val mappedToken = shell.loadSessionToken(id).ifBlank {
            if (id == shell.loadLastSessionId()) shell.loadLastSessionToken() else ""
        }
        // ★ 字典里没有就**先问引擎那张表** ✓ 再退回本次连接的令牌 ✓（2026-10-06 第八次现场 ✓）：
        //   新建会话的令牌是执行端发的 ✓ 只有引擎那张表知道 ✓（表级通路没接上时这里是空串 ✓）
        val engineToken = engineTokenFor(id)
        // ★★ **这里刻意【不**把 `connToken` 接进回落链** ✓（2026-10-06 改名不通的真根因 ✓）：
        //
        // 原因：`connToken` 读的是**客户端 prefs** 里那份，而它的更新发生在
        // `TerminalSession.onHandshake` —— 比本函数晚。所以在"刚握手完、还没来得及
        // 回写 prefs"的那段窗口里，它读到的还是**上一次连接**的令牌；一旦导进引擎，
        // 就会把 `HELLO_OK` 刚交下来的**本次**令牌覆盖掉 ✗，之后所有走
        // 「回落握手令牌」的操作（改名 / 附着 / 结束 / 清日志）全部带错令牌。
        // 真机现场：同一次握手里，服务端自己的令牌 sha=eb442103，而客户端发出去的
        // 是上一次的 a60b7459。
        //
        // 而"客户端重启后引擎里没有令牌"这件正事，已经由 `ShellLink.pendingAttachToken`
        // 在 `nativeHello` **之前**补写好了 ✓ —— 不需要在这里再补一次 ✗。
        // 目标就是本次连接的自动会话时，引擎里本来就是对的，**什么都不用导** ✓。
        val tokenForTarget = mappedToken.ifBlank { engineToken }
        // ★★ 注定被拒的那一次**不要发** ✗（2026-10-06 真机缺陷第九次的第三类 ✓）★★
        //
        // 目标是「家」、而本机表与引擎表**都没有它的令牌** ⇒ 引擎槽位里装的是本次握手的
        // 令牌 ✓ 发出去必然被执行端拒（真机原话：`rejected a bad attach token (32 byte(s)
        // presented…; the session wants sha=…, handshake #1, this connection is handshake #8)` ✓）。
        // 与其白撞一次、还让用户对着"历史没了"发呆 ✓ 不如当场走自愈那条路 ✓
        // 并**明确告诉他**"原来那条回不去了，已经落到 xxxx" ✓。
        // ⚠️ 只在**自动附回**（`auto = true`）时这么做 ✗：用户手点的附着要照旧发出去、
        // 由执行端给答案 ✓（那条路失败后同样会自愈 ✓ 见 [onSessionError] ✓）。
        if (auto && id == shell.loadLastSessionId() && tokenForTarget.isEmpty()) {
            adoptLog("stage=attach id=${shortId(id)} from=home skip=no-token (doomed)")
            fallbackAfterHomeUnreachable(reason = "no-token")
            return false
        }
        if (tokenForTarget.isNotEmpty()) {
            runCatching { api.importTokenTable("$id:$tokenForTarget") }
        }
        // 只是**记录这次用的是哪一份**（给日志与来源显示看 ✓），不再拿它去覆盖引擎。
        attachTokenUsed = tokenForTarget.ifBlank { connToken }
        // 记下"这次请求打的是谁" ✓ —— 失败时要靠它判断"失败的是不是家" ✓
        attachTargetId = id

        // 令牌**来源**要能看见 ✗（不打印令牌本身 ✓）—— 真机缺陷第七、八次都是"令牌不对"
        // 却没有任何一行日志能看出来 ✓ 现在 map / engine 命中就是对的 ✓ 落到 conn 就要当心 ✓
        adoptLog(
            "stage=attach id=${shortId(id)} from=${if (id == currentId) "home" else "pick"} " +
                "tok=" +
                when {
                    mappedToken.isNotBlank() -> "map"
                    engineToken.isNotBlank() -> "engine"
                    connToken.isNotBlank() -> "conn"
                    else -> "none"
                } +
                " seq=0",
        )
        attachBusy = true
        listError = null
        if (runCatching { api.attach(id, 0L) }.getOrDefault(false)) {
            replayStarted = false
            // 诊断计数按"这一轮附着"重置（见 [onSessionReplay] 的日志）
            replayFedTotal = 0
            replayHeadDumped = false
            // ⚠️ 不在这里清屏 —— 按协议约定 / 引擎实现：
            //   `SESSION_OK` → 定位标记 → 若干 `SESSION_REPLAY`（数据）……
            //   清屏发生在第一块非空回放到达时，见 [onSessionReplay]
            //   （先清屏再等回放 = 中间那段空白期用户会以为"会话没了"）。
            if (!auto) listNotice = appContext.getString(R.string.sess_attach_sent, titleOf(id))
            return true
        }
        attachBusy = false
        attachTargetId = ""
        if (!auto) listError = appContext.getString(R.string.sess_request_failed)
        return false
    }

    /**
     * 记下"**要回到哪儿**"（`last_session_id` / `last_session_token` 那一对）。
     *
     * ⚠️ 只有"确定这就是我要待着的会话"时才写 ✗ —— 附回成功、或认领到了本次这条会话时。
     * **兜底验证（[beginAdoptionWalk]）绝不能调它** ✗：那条路只是"猜哪条是本机的"，
     * 猜出来的结果写进这里就会把"上次待过的会话"顶掉，用户再也回不去 ✓（真机缺陷的后果 ✓）。
     *
     * ⚠️ **令牌为空就整对都不写** ✗（2026-10-06 真机缺陷第七次 ✓）——
     * 写一半（只写 id、留旧令牌，或者把空令牌配到新 id 上）就是"旧 id 配新令牌"那种坏数据 ✓，
     * 而它只会在下一次重连时以 `bad attach token` 的形式爆出来 ✓ 那时已经离现场很远了 ✓。
     *
     * ★ 令牌取值**以引擎那张表为准** ✓（2026-10-06 第八次真机现场 ✓）：
     *   每条会话的令牌是**执行端发下来的** ✓（带在 `SESSION_OK` 里，引擎按会话 id 记进它那张表 ✓），
     *   所以表里那一份**永远比我们手里猜的准** ✓ 尤其是"本次连接刚建出来的会话"——
     *   它的令牌**不是**本次连接的握手令牌 ✗ 拿握手令牌去配它，下次必被
     *   `rejected a bad attach token` ✓（真机现场就是这么来的 ✓）。
     *   [fallbackToken] 只在引擎给不出值时用 ✓（表级通路还没接上时就是这种情况 ✓）。
     */
    private fun rememberHome(id: String, fallbackToken: String) {
        if (id.isBlank()) return
        val fromEngine = engineTokenFor(id)
        val token = fromEngine.ifBlank { fallbackToken }
        if (token.isBlank()) {
            adoptLog("stage=pair home=skip reason=no-token id=${shortId(id)}")
            return
        }
        shell.saveLastSession(id, token)
        shell.saveSessionToken(id, token)
    }

    /**
     * 记下"**本次连接自己的自动会话**"（`own_session_id` / `own_session_token` 那一对）。
     *
     * 认领、兜底验证都写这一对 ✓ —— 它**不动 `last_session_id`** ✗（见 [rememberHome] 的注释 ✓）。
     * 令牌顺手进小字典 ✓ 以后手动附这条会话时按 id 就能查到它自己那份 ✓。
     * 同样**令牌为空就整对都不写** ✗（理由见 [rememberHome] ✓）。
     */
    private fun rememberOwn(id: String, token: String) {
        if (id.isBlank()) return
        if (token.isBlank()) {
            adoptLog("stage=pair own=skip reason=no-token id=${shortId(id)}")
            return
        }
        shell.saveOwnSessionId(id)
        shell.saveOwnSessionToken(token)
        shell.saveSessionToken(id, token)
    }

    /**
     * 从**引擎那张表**里取某条会话自己的令牌 ✓（2026-10-06 用户追加 ✓）。
     *
     * 表级 JNI 还没接上（或者表里没有这条）⇒ 返回空串 ✓ 调用方一律退回手里的值 ✓。
     * 表格式：每行 `id:hex` ✓ 行间换行 ✓ 与本地 `session_tokens` 完全一致 ✓
     * （见 `TerminalSession.exportSessionTokens()` ✓）。
     */
    private fun engineTokenFor(id: String): String {
        if (id.isBlank()) return ""
        val table = runCatching { api.exportTokenTable() }.getOrDefault("")
        if (table.isBlank()) return ""
        for (line in table.lineSequence()) {
            val at = line.indexOf(':')
            if (at <= 0) continue
            if (line.substring(0, at).trim() == id) return line.substring(at + 1).trim()
        }
        return ""
    }

    /** 断开附着（不结束那个会话）。 */
    fun detach() {
        val id = currentId
        if (id.isBlank()) {
            listNotice = appContext.getString(R.string.sess_no_current)
            return
        }
        if (api.available && runCatching { api.detach(id) }.getOrDefault(false)) {
            listNotice = appContext.getString(R.string.sess_detach_sent)
        } else {
            // 协议侧没接上也要能"本地断开"：不然用户被一个附着的影子绑住
            listNotice = appContext.getString(R.string.sess_detached_local)
        }
    }

    /** 结束一个会话（界面先确认）。 */
    fun kill(id: String) {
        pendingKill = null
        if (!api.available) {
            listError = appContext.getString(R.string.sess_unavailable_short)
            return
        }
        if (!runCatching { api.kill(id) }.getOrDefault(false)) {
            listError = appContext.getString(R.string.sess_request_failed)
            return
        }
        listError = null
        listNotice = appContext.getString(R.string.sess_kill_sent, titleOf(id))
        if (id == currentId) {
            currentId = ""
            // id 与令牌**成对清** ✓（只清 id 会留下一份没用的令牌，下次握手还会被导进引擎 ✓）
            shell.saveLastSession("", "")
            replayStarted = false
            pendingReplay.clear()
        }
    }

    /**
     * 清理某个会话的日志。
     *
     * 两条路：
     * * 协议侧支持（[SessionApi.clearLog] 返回 true）→ 交给它；
     * * 不支持 → 退回文件通道：往日志路径上传一个 0 字节文件，
     *   执行端 `begin_write(offset = 0)` 是 `truncate(true)`（见
     *   `crates/bshell-core/src/file.rs`）⇒ 文件被清空。
     *
     * ⚠️ 已知假设：执行端如果是拿着 fd 一直 append 写日志的，`O_APPEND` 的写入
     * 永远落在"当前文件末尾"，截断之后末尾就是 0，所以日志会从头上重新开始
     * （写者不能自己缓存 offset —— 那才会写出一段空洞，这一点要协议侧确认）。
     */
    fun clearLog(id: String) {
        pendingClear = null
        if (api.available && runCatching { api.clearLog(id) }.getOrDefault(false)) {
            listError = null
            listNotice = appContext.getString(R.string.sess_clear_sent, titleOf(id))
            return
        }
        val link = shell.currentLink()
        if (link == null || !shell.connected) {
            listError = appContext.getString(R.string.sess_need_link)
            return
        }
        if (shell.btDownload?.running == true) {
            listError = appContext.getString(R.string.sess_file_busy)
            return
        }
        val empty = runCatching {
            File(appContext.cacheDir, EMPTY_UPLOAD_NAME).apply { writeBytes(ByteArray(0)) }
        }.getOrNull()
        if (empty == null) {
            listError = appContext.getString(R.string.sess_clear_prepare_failed)
            return
        }
        val upload = BluetoothUpload(appContext)
        clearUpload = upload
        clearTicks = 0
        listError = null
        listNotice = appContext.getString(R.string.sess_clear_started, titleOf(id))
        upload.start(link, empty.absolutePath, logPathOf(id))
        main.removeCallbacks(clearWatch)
        main.post(clearWatch)
    }

    /** 忘掉"本机记录的会话"（不动执行端）。 */
    fun forgetCurrent() {
        currentId = ""
        replayStarted = false
        shell.saveLastSession("", "")
        pendingReplay.clear()
        listNotice = appContext.getString(R.string.sess_forgotten)
    }

    // -----------------------------------------------------------------------
    // 新建会话（2026-10-06 用户要的 ✓）
    //
    // 三件事按顺序：
    //   1. 用户在覆盖层里选身份与尺寸（[newElevate] / [newCols] / [newRows] ✓）
    //   2. 发起：[SessionApi.createSession] ⇒ 成功时执行端会回一条该会话的 `SESSION_INFO`
    //      （**沿用现有通路** ✓ 不新造事件类型 ✓）
    //   3. 拿到那条 `SESSION_INFO` 的 id ⇒ [attachInternal] 自动切过去 ✓（用户明确要的 ✓）
    // 兜底：等不到 `SESSION_INFO` 就刷新一次列表，找"发起之前没见过的那条" ⇒ 一样切过去 ✓；
    //       再找不到就**如实报一句**（不断开连接 ✗ 不静默 ✗）。
    // -----------------------------------------------------------------------

    /** 覆盖层里「新建」那块选择区是不是开着。 */
    var newPanelOpen by mutableStateOf(false)
        private set

    /** 待建会话的执行身份：0 普通 / 1 root / 2 Shizuku（默认跟随当前连接 ✓）。 */
    var newElevate by mutableIntStateOf(SessionInfo.ELEVATE_NORMAL)
        private set

    /** 待建会话的尺寸（默认跟随当前终端 ✓）。 */
    var newCols by mutableIntStateOf(DEFAULT_COLS)
        private set
    var newRows by mutableIntStateOf(DEFAULT_ROWS)
        private set

    /** 建会话时顺手起的名字（**可选** ✓ 留空就不起名 ⇒ 列表里只显示短 id ✓）。 */
    var newName by mutableStateOf("")
        private set

    /**
     * ★ 2026-10-07（用户要求：凭据可选、创建时选）★
     * 这条新会话要不要**凭据**（`false` = 要，与以前一样 ✓）。
     *
     * 为什么要有它 ✗：令牌是**每条会话各自一份**的随机数 ✓ 只在创建它的那条
     * 连接的 `SESSION_OK` 里给过一次 ✗ ⇒ 另一台设备（或者同一个 App 重装之后）
     * **拿不到它** ⇒ 那条会话对别的设备就是**永远打不开** ✓
     * 用户原话：「多会话不应该需要凭据才能连接，否则无法在多设备使用同一个会话」✓。
     *
     * 勾上 ⇒ 这条会话不设令牌 ⇒ 任何设备连上都能附上去 ✓
     * 不勾（默认）⇒ 与以前**完全一样** ✓ 只有拿着它令牌的那条连接能操作它 ✓。
     *
     * ⚠️ **默认关** ✓：凭据是安全特性 ✓ 默认必须是安全的那一侧 ✓
     * 用户要"多设备共用"时显式勾一下即可 ✓。
     */
    var newOpen by mutableStateOf(false)
        private set

    /** 正在等执行端回话（界面显示"正在新建…"✓）。 */
    var newBusy by mutableStateOf(false)
        private set

    /** 新建失败/没接上的一句话说明（界面红字 ✓）。 */
    var newError by mutableStateOf<String?>(null)
        private set

    /** 打开选择区，并把默认值填成"当前连接的身份 + 当前终端的尺寸" ✓。 */
    fun openNewPanel() {
        newPanelOpen = true
        newError = null
        // 身份默认跟随当前连接（连接设置页那个下拉是同一个来源 ✓）
        newElevate = shell.loadElevate().coerceIn(
            SessionInfo.ELEVATE_NORMAL,
            SessionInfo.ELEVATE_SHIZUKU,
        )
        // 尺寸默认跟随当前终端 ✓（拿不到就用 80x24 ✓）
        val term = shell.terminal
        newCols = (term?.terminalCols() ?: DEFAULT_COLS).coerceIn(MIN_COLS, MAX_COLS)
        newRows = (term?.terminalRows() ?: DEFAULT_ROWS).coerceIn(MIN_ROWS, MAX_ROWS)
    }

    fun closeNewPanel() {
        newPanelOpen = false
        newError = null
    }

    /**
     * 选执行身份。
     *
     * ⚠️ 名字**不能**叫 `setNewElevate` ✗：`newElevate` 是 `var … private set` ✓
     * Kotlin 会为它生成一个 `setNewElevate(I)V` ✗ 和方法撞 JVM 签名 ✗
     * （这个工程在 `overlayOpen` 上踩过一次 ✓ 现在统一用"动词开头"的名字 ✓）。
     */
    fun pickNewElevate(v: Int) {
        newElevate = v.coerceIn(SessionInfo.ELEVATE_NORMAL, SessionInfo.ELEVATE_SHIZUKU)
    }

    /**
     * ★ 2026-10-07（用户要求：凭据可选、创建时选）★
     * 切换"这条新会话要不要凭据" ✓（`false` = 要，与以前一样 ✓）。
     *
     * ⚠️ 名字用"动词开头"的 `pickNewOpen` ✗ 不能叫 `setNewOpen`
     * （`newOpen` 是 `var … private set` ⇒ Kotlin 会生成 `setNewOpen` ✗
     *  撞 JVM 签名 —— 见 [pickNewElevate] 的注释 ✓）。
     */
    fun pickNewOpen(open: Boolean) {
        newOpen = open
    }

    /** 改尺寸（输入来自界面 ✓ 这里只做范围夹取，不合法就退回默认 ✓）。 */
    fun updateNewCols(v: Int) {
        newCols = if (v in MIN_COLS..MAX_COLS) v else DEFAULT_COLS
    }

    fun updateNewRows(v: Int) {
        newRows = if (v in MIN_ROWS..MAX_ROWS) v else DEFAULT_ROWS
    }

    /** 改"建会话时顺手起的名字" ✓（清洗与截断走与改名同一条路 ✓）。 */
    fun updateNewName(v: String) {
        newName = sanitizeNameInput(v)
    }

    /**
     * 输入框里逐字过滤（界面用 ✓）：清洗 + 按**字符数**截到上限 ✓。
     *
     * 与落盘前那一层是**同一个** [TerminalSession.sanitizeSessionName] ✓
     * —— 界面挡住"打字打太长" ✓ 存储挡住"别的调用方乱传" ✓ 两层都做是有意的 ✓。
     */
    fun sanitizeNameInput(v: String): String = shell.sanitizeSessionName(v, trim = false)

    /** 名称最长几个字符（界面提示与输入过滤都用它 ✓）。 */
    val sessionNameMax: Int get() = TerminalSession.SESSION_NAME_MAX

    /** **发起新建**（界面那颗「创建并附着」✓）。 */
    fun confirmNewSession() {
        if (newBusy) return
        newError = null
        if (!api.available) {
            newError = appContext.getString(R.string.sess_unavailable_short)
            return
        }
        if (!shell.connected) {
            newError = appContext.getString(R.string.sess_need_link)
            return
        }
        // 记下"发起之前已经有哪些会话" ✓ —— 万一 SESSION_INFO 没回来，
        // 就用"列表里新出现的那条"兜底认出它 ✓
        newBeforeIds = sessions.map { it.id }.toSet()
        newPending = true
        newBusy = true
        newAnyReply = false
        reqSeqAtNew = shell.currentLink()?.receivedSeq ?: 0L
        main.removeCallbacks(newWatchdog)
        main.postDelayed(newWatchdog, NEW_TIMEOUT_MS)
        when (api.createSession(newCols, newRows, newElevate, newOpen)) {
            SessionApi.CreateResult.QUEUED -> {
                adoptLog(
                    "stage=new sent cols=$newCols rows=$newRows elevate=$newElevate " +
                        "open=$newOpen",
                )
            }
            SessionApi.CreateResult.NOT_WIRED -> {
                newPending = false
                newBusy = false
                main.removeCallbacks(newWatchdog)
                newError = appContext.getString(R.string.sess_new_not_wired)
            }
            SessionApi.CreateResult.FAILED -> {
                newPending = false
                newBusy = false
                main.removeCallbacks(newWatchdog)
                newError = appContext.getString(R.string.sess_request_failed)
            }
        }
    }

    /**
     * 新会话的信息到了（由 [onSessionInfo] 转过来 ✓）⇒ 自动切过去 ✓。
     *
     * 判据：这次新建还挂着（[newPending] ✓）**且**这是一条"真会话"（有创建时间 ⇒ 不是
     * `SESSION_OK` 那种三字段的桩 ✓）**且**它的 id 是我们发起之前没见过的 ✓。
     */
    private fun maybeAdoptNewSession(info: SessionInfo) {
        if (!newPending) return
        if (info.createdAtMs <= 0L) return          // SESSION_OK 的桩，不是新会话 ✓
        if (info.id in newBeforeIds) return         // 早就有了，不是这次建的 ✓
        newPending = false
        newBusy = false
        main.removeCallbacks(newWatchdog)
        newPanelOpen = false
        // ★ 建会话时顺手起的名字：这时才拿得到真实 id ✓
        //   2026-10-06 改成协议字段之后：**先补发一条改名给执行端** ✓（名字跟着会话走 ✓
        //   另一台设备也看得到 ✓），本地表同时记一份当兜底 ✓。
        //   ⚠️ **不扩展 `SESSION_NEW`** ✗（那是零协议风险的考虑 ✓ 见用户要求第 4 条 ✓）。
        if (newName.isNotBlank()) {
            val wanted = shell.sanitizeSessionName(newName)
            shell.saveSessionName(info.id, wanted)
            sessionNames = shell.sessionNames()
            newName = ""
            val result = if (api.available && shell.connected) {
                runCatching { api.renameSession(info.id, wanted) }
                    .getOrDefault(SessionApi.RenameResult.FAILED)
            } else {
                SessionApi.RenameResult.NOT_SUPPORTED
            }
            adoptLog(
                "stage=rename id=${info.shortId} name=set-on-create proto=$result " +
                    "rows=${shell.sessionNameCount()}",
            )
            if (result != SessionApi.RenameResult.QUEUED) {
                // 执行端收不到（老版本 / 没连上）⇒ 如实说一句，别让用户以为对方也看得到
                listNotice = appContext.getString(R.string.sess_rename_local_only, wanted)
            }
        } else {
            newName = ""
        }
        listNotice = listNotice ?: appContext.getString(R.string.sess_new_created, titleOf(info.id))
        adoptLog("stage=new id=${info.shortId} attach=auto")
        // ★ 附着**之前**先同步一次表 ✓（2026-10-06 追加 ✓）：
        //   执行端在建会话时就把"这条会话自己的令牌"交给了引擎 ✓ 引擎记进它那张表 ✓ ——
        //   先导出来合并落盘，紧接着的 [attachInternal] 就能按 id 从表里取到**它自己那份** ✓
        //   而不是退回本次连接的握手令牌 ✗（拿握手令牌去配它，必被
        //   `rejected a bad attach token` ✓ 真机现场就是这么来的 ✓）。
        syncTokenTable()
        // ★ 用户明确要求：建好之后**自动切过去** ✓
        attachInternal(info.id, auto = false)
    }

    /** 等不到 `SESSION_INFO` ⇒ 刷新一次列表，用"新出现的那条"兜底 ✓（见 [newWatchdog] ✓）。 */
    private fun fallbackFindNewSession(items: List<SessionInfo>) {
        if (!newPending) return
        // ⚠️ 只有"发起之前确实看过列表"才敢用这个兜底 ✗ ——
        //    快照是空的时候，列表里任何一条都会被当成"新出现的" ✓ 那就可能附到别人的会话上 ✗
        //    （这种情形下只信 `SESSION_INFO` 那条主路径 ✓ 见 [maybeAdoptNewSession] ✓）
        if (newBeforeIds.isEmpty()) {
            newPending = false
            newBusy = false
            newError = appContext.getString(R.string.sess_new_timeout)
            adoptLog("stage=new timeout reason=no-snapshot listed=${items.size}")
            return
        }
        val fresh = items.firstOrNull { it.id !in newBeforeIds && it.createdAtMs > 0L }
        if (fresh != null) {
            maybeAdoptNewSession(fresh)
            return
        }
        newPending = false
        newBusy = false
        newError = appContext.getString(R.string.sess_new_timeout)
        adoptLog("stage=new timeout listed=${items.size}")
    }

    fun askKill(id: String) {
        pendingKill = id
    }

    fun askClear(id: String) {
        pendingClear = id
    }

    fun cancelConfirm() {
        pendingKill = null
        pendingClear = null
    }

    /** 列表里某个会话的日志路径（协议给了就用它，没给就按默认相对路径）。 */
    fun logPathOf(id: String): String {
        val known = sessions.firstOrNull { it.id == id }?.logPath?.trim().orEmpty()
        return known.ifEmpty { SessionInfo.DEFAULT_LOG_PATTERN.replace("%s", id) }
    }

    // -----------------------------------------------------------------------
    // SessionApi.Listener —— 一律先回主线程
    // -----------------------------------------------------------------------

    override fun onSessionList(items: List<SessionInfo>) {
        main.post {
            main.removeCallbacks(listWatchdog)
            listBusy = false
            newAnyReply = true
            sessions = items
            // ★ 执行端给的名称也镜像一份到本地表 ✓（2026-10-06 协议字段改造 ✓）：
            //   好处是"执行端暂时没报名字"时（老版本混用 / 列表来晚了一步）
            //   界面仍然显示得出上次看到的那个名字 ✓
            //   ⚠️ 只**写不删** ✗：字段为空时**不清**本地那份 —— 因为空串既可能是
            //   "这条会话没名字"、也可能是"老执行端只有 14 个字段" ✗ 分不出来就不能删 ✓。
            //   （真正的清除走改名那条路 ✓ 那时协议与本地一起清 ✓）
            var mirrored = 0
            items.forEach { info ->
                if (info.name.isNotBlank() && shell.loadSessionName(info.id) != info.name) {
                    shell.saveSessionName(info.id, info.name)
                    mirrored++
                }
            }
            if (mirrored > 0) sessionNames = shell.sessionNames()
            when {
                // 握手后那一份（认领 + 决定附回）—— 见 [onHandshakeList]
                handshakeListPending -> {
                    handshakeListPending = false
                    onHandshakeList(items)
                }
                // 新建会话的兜底：看门狗拉回来的这份列表里，有没有"发起之前没见过的那条" ✓
                newPending -> fallbackFindNewSession(items)
                // 认领的兜底路径（协议没给 own 时逐条附身验证）
                adoptWalking -> beginAdoptionWalk(items)
                items.isEmpty() -> listNotice = appContext.getString(R.string.sess_empty)
            }
        }
    }

    // -----------------------------------------------------------------------
    // 认领本机这次的新会话（"杀掉 App 再回来还能接上"的前提）
    //
    // 2026-10-06 真机缺陷（第二次）：以前这里"挑一条最像的"就直接存下来，
    // 结果挑到一条旧会话，还配了本次连接的令牌，下次附回被判 bad attach token。
    // 现在两条硬规矩：
    //   1. 有协议判据（SESSION_INFO 第 14 个字段 own = 1）就只信它；
    //   2. 没有判据时，启发式挑出来的候选必须拿一次附身去验证，
    //      成功（SESSION_OK(attached=1) 或第一块回放到了）才存。
    //      —— 顺带把"令牌配不配得上这条会话"一起验了。
    // 于是无论如何都不会再把一个猜出来的 (id, 令牌) 对写进 prefs。
    // -----------------------------------------------------------------------

    /** 开始认领：拉一次列表（见上面那块注释）。 */
    private fun beginAdoption() {
        adoptWalking = true
        adoptRetried = false
        adoptCandidates = emptyList()
        adoptIndex = 0
        refreshSessions()
    }

    /** 列表到了，排好候选，从第一个开始验。 */
    private fun beginAdoptionWalk(items: List<SessionInfo>) {
        val ordered = orderCandidates(items)
        if (ordered.isEmpty()) {
            // 一条都没有：多半是 SESSION_LIST 抢在"会话注册"前面到了，再等一拍试一次。
            if (!adoptRetried) {
                adoptRetried = true
                main.postDelayed({
                    if (adoptWalking && shell.connected) refreshSessions()
                }, ADOPT_RETRY_MS)
            } else {
                endAdoption()
            }
            return
        }
        adoptCandidates = ordered
        adoptIndex = 0
        nextCandidate()
    }

    /**
     * 候选排序（每一档内部都按"新的靠前"）：
     *   1. own = 1（协议判据，最硬）；
     *   2. attached = 1（启发式：本机那条自动会话在执行端建立时就被挂上了）；
     *   3. 其余（兜底）。
     * 只取前 [ADOPT_MAX_CANDIDATES] 条，逐条附身验证，失败就换下一条。
     */
    private fun orderCandidates(items: List<SessionInfo>): List<SessionInfo> {
        val newestFirst = items.sortedByDescending { it.createdAtMs }
        val own = newestFirst.filter { it.ownSession }
        val attached = newestFirst.filter { it.attached && !it.ownSession }
        val rest = newestFirst.filter { !it.attached && !it.ownSession }
        return (own + attached + rest).take(ADOPT_MAX_CANDIDATES)
    }

    private fun nextCandidate() {
        val candidate = adoptCandidates.getOrNull(adoptIndex)
        if (candidate == null) {
            endAdoption()
            return
        }
        if (candidate.ownSession) {
            // 协议判据，不必再附一次，直接记下这一对。
            // 令牌按目标选：本机这条是本次连接建的，所以用本次连接那份。
            // ⚠️ 只写 **own 那一对** ✓ 不动 `last_session_id` ✗（见 [rememberHome] ✓）
            //
            // 自愈 walk 里**不该**走到这儿 ✗（候选已经把本次自动会话排除了 ✓）——
            // 万一走到，就等于"只能落 own"⇒ 按自愈的兜底语义收场 ✓（别留半个 walking 标志 ✓）
            if (healWalking) {
                adoptWalking = false
                healWalking = false
                main.removeCallbacks(adoptWatchdog)
                adoptCandidates = emptyList()
                adoptIndex = 0
                val dead = healDeadHome
                healDeadHome = ""
                healFallbackToOwn(dead)
                return
            }
            adoptWalking = false
            main.removeCallbacks(adoptWatchdog)
            currentId = candidate.id
            rememberOwn(
                candidate.id,
                shell.loadSessionToken(candidate.id).ifBlank { shell.loadAttachToken() },
            )
            listNotice = appContext.getString(R.string.sess_adopted_own, titleOf(candidate.id))
            return
        }
        // 启发式候选：附一次验证（成功走 finishAdoptionSuccess）。
        adoptLog(
            "stage=${if (healWalking) "home-heal" else "walk"} " +
                "try=${adoptIndex + 1}/${adoptCandidates.size} id=${candidate.shortId}",
        )
        main.removeCallbacks(adoptWatchdog)
        // 自愈要快 ✗（用户要求：别把自愈拖成一条长延迟 ✓）⇒ 每条只等 HEAL_ATTEMPT_TIMEOUT_MS ✓
        main.postDelayed(
            adoptWatchdog,
            if (healWalking) HEAL_ATTEMPT_TIMEOUT_MS else ADOPT_ATTEMPT_TIMEOUT_MS,
        )
        if (!attachInternal(candidate.id, auto = true)) {
            advanceAdoption()
        }
    }

    /**
     * **正在试的那个候选 id**（两条 walk 共用 ✓ 2026-10-06 真机缺陷第十次 ✓）。
     *
     * 判"这一次附着成没成"**只能认它** ✗ —— 不能认 `currentId`（它可能被别的路径改过 ✓）、
     * 更不能认"列表里有没有这条"（列表只说明它在，不说明我们附上了 ✗）。
     */
    private fun currentWalkId(): String =
        if (adoptWalking || healWalking) adoptCandidates.getOrNull(adoptIndex)?.id.orEmpty() else ""

    /** 换下一个候选（失败与超时都走这里）。 */
    private fun advanceAdoption() {
        main.removeCallbacks(adoptWatchdog)
        if (!adoptWalking && !healWalking) return
        // 上一次尝试可能把 currentId 停在那条没附上的候选上，恢复成本机记着的那条。
        currentId = shell.loadLastSessionId()
        attachBusy = false
        adoptIndex++
        if (adoptIndex >= adoptCandidates.size) {
            endAdoption()
            return
        }
        nextCandidate()
    }

    /**
     * 验证成功（`SESSION_OK(attached=1)` 或第一块回放）⇒ 收场。
     *
     * 两条 walk 的**语义不同** ✗，所以收场也分开：
     *   * **认领 walk**（[adoptWalking]）：只是"猜哪条是本机的"（真机上它猜中的是
     *     **本次新建**的会话 ✗）⇒ **只写 own 那一对** ✓ 绝不写 `last_session_id` ✗ ——
     *     把这个猜的结果当成家，就会把"上次待过的会话"顶掉 ⇒ 用户再也回不去 ✓
     *   * **自愈 walk**（[healWalking]）：目的是"把用户送回他上次待着的地方" ✓
     *     候选还**必须是有令牌的**（[startHealWalk] ✓）⇒ 附成功就是真的可用 ✓
     *     ⇒ **这时才把家写成它** ✓（用户批的就是这一条 ✓）
     *
     * @param token 这次**附身真正用的**那份令牌 ✓（为空就只记 id、不碰令牌表 ✓）
     */
    private fun finishAdoptionSuccess(id: String, token: String) {
        main.removeCallbacks(adoptWatchdog)
        val wasHeal = healWalking
        adoptWalking = false
        healWalking = false
        adoptCandidates = emptyList()
        adoptIndex = 0
        if (wasHeal) {
            // ★ 家 = 真正附上的那条 ✓（连同它自己的令牌 ✓ 见用户要求第 3 条 ✓）
            rememberHome(id, token)
            syncTokenTable()
            val notice = appContext.getString(
                R.string.sess_home_healed_old,
                titleOf(healDeadHome),
                titleOf(id),
            )
            listNotice = notice
            shell.localNotice(notice)
            adoptLog("stage=home-heal reason=walk dead=${shortId(healDeadHome)} to=${shortId(id)}")
        } else {
            rememberOwn(id, token)
            // 认领成功也算"表变了" ✓（own 那一对刚写进去 ✓ 见用户要求 3 ✓）
            syncTokenTable()
            listNotice = appContext.getString(R.string.sess_adopted_own, titleOf(id))
            adoptLog(
                "stage=walk done verified=${shortId(id)} tok=${if (token.isBlank()) "none" else "ok"} " +
                    "home=${shell.loadLastSessionId().ifEmpty { "none" }} (unchanged)",
            )
        }
        healDeadHome = ""
    }

    /**
     * 一个都没验过：收场 —— **不断连接、不计任何数** ✓。
     *
     * 自愈 walk 全败 ⇒ 才落 own ✓（用户要求第 3 条 ✓）：
     * 这时屏幕上是个空提示符，所以提示必须如实（[sess_home_healed] 那句会说明落到了哪条 ✓）。
     */
    private fun endAdoption() {
        main.removeCallbacks(adoptWatchdog)
        val wasHeal = healWalking
        val dead = healDeadHome
        val tried = adoptCandidates.size
        adoptWalking = false
        healWalking = false
        adoptCandidates = emptyList()
        adoptIndex = 0
        attachBusy = false
        healDeadHome = ""
        if (wasHeal) {
            adoptLog("stage=home-heal reason=walk-failed dead=${shortId(dead)} tried=$tried to=own")
            healFallbackToOwn(dead)
            return
        }
        currentId = shell.loadLastSessionId()
        listNotice = appContext.getString(R.string.sess_adopt_failed)
        adoptLog("stage=walk done verified=none")
    }

    /**
     * 自愈**走一遍 walk**：挑一条"本机确实有它令牌"的在线会话附上去 ✓
     * （2026-10-06 用户批的方案 ✓）。
     *
     * 候选怎么筛（用户定的三条约束，一条都没放宽 ✗）：
     *   1. **只挑有凭据的**：本地字典或引擎那张表里必须有它自己那份令牌 ✓
     *      —— 没有令牌的一律不试 ✗（否则又是一次注定被拒的白撞 ✓
     *      正是用户报的那个缺陷本身 ✓）；
     *   2. 排除**死掉的那条**（[dead]）与**本次连接的自动会话** ✓
     *      —— 后者是最后兜底（[healFallbackToOwn] ✓），它通常只有一个空提示符 ✓
     *      放在候选里就会"抢先成功"⇒ 直接把用户送回空屏幕 ✗（用户明确否掉了这个效果 ✓）；
     *   3. 按**日志字节数从多到少**排 ✓ 再取前 [HEAL_MAX_CANDIDATES] 条 ——
     *      历史越多的那条越可能是"用户上次待着的地方" ✓ 也正是他要看回来的东西 ✓。
     */
    private fun startHealWalk(dead: String, reason: String) {
        val ownId = shell.loadOwnSessionId()
        val candidates = sessions
            .filter { it.id != dead && it.id != ownId }
            .filter { shell.loadSessionToken(it.id).isNotBlank() || engineTokenFor(it.id).isNotBlank() }
            .sortedByDescending { it.logBytes }
            .take(HEAL_MAX_CANDIDATES)
        adoptLog(
            "stage=home-heal reason=$reason dead=${shortId(dead)} try-walk n=${candidates.size} " +
                "cand=[${candidates.joinToString(",") { "${it.shortId}:${it.logBytes}B" }}]",
        )
        if (candidates.isEmpty()) {
            // 一条有凭据的都没有 ⇒ 只能落 own ✓（提示里如实说明 ✓）
            healFallbackToOwn(dead)
            return
        }
        healWalking = true
        healDeadHome = dead
        adoptWalking = false
        adoptRetried = false
        adoptCandidates = candidates
        adoptIndex = 0
        // 先说一句"正在换一条" ✓ 走到哪条成功再改成"已经回到 xxx" ✓
        val pending = appContext.getString(R.string.sess_home_unreachable, titleOf(dead))
        listNotice = pending
        shell.localNotice(pending)
        nextCandidate()
    }

    /**
     * 自愈最后的兜底：落到**本次连接的自动会话** ✓（令牌就是本次握手令牌 ✓）。
     *
     * 这条路上屏幕里通常只有一个空提示符 ⇒ 提示必须说清楚"原来那条回不去了" ✓
     * （[sess_home_healed] ✓）—— 静默是绝对不行的 ✗（用户原话：那样他会觉得历史没了 ✓）。
     */
    private fun healFallbackToOwn(dead: String) {
        val ownId = shell.loadOwnSessionId()
        val ownToken = shell.loadOwnSessionToken()
        if (ownId.isNotBlank()) {
            rememberHome(ownId, ownToken.ifBlank { shell.loadAttachToken() })
            val notice = appContext.getString(
                R.string.sess_home_healed,
                titleOf(dead),
                titleOf(ownId),
            )
            listNotice = notice
            shell.localNotice(notice)
            adoptLog("stage=home-heal reason=own-fallback dead=${shortId(dead)} to=${shortId(ownId)}")
        } else {
            val notice = appContext.getString(R.string.sess_home_unreachable, titleOf(dead))
            listNotice = notice
            shell.localNotice(notice)
            adoptLog("stage=home-heal reason=own-fallback dead=${shortId(dead)} to=none")
        }
    }

    override fun onSessionInfo(info: SessionInfo) {
        main.post {
            // 会话侧消息到了 ⇒ "一个应答都没收到"这个前提不成立了 ✓（见 EOF 翻译那段 ✓）
            newAnyReply = true
            val idx = sessions.indexOfFirst { it.id == info.id }
            // `SESSION_OK`（脱附 / 附着的确认）和会话列表共用同一个 kind，
            // 而它只带 `id / next_seq / attached` 三个字段 ⇒ 到了这里就是一条
            // "其它字段全是 0"的桩（`createdAtMs <= 0`；真会话不可能建于 Unix 0）。
            // 桩只用来更新 `attached` 位：
            //   * 列表里已有它 → 只改那一位，不拿 0 覆盖真实的尺寸/占用；
            //   * 列表里还没有它 → 不造行（造出来就是一条"0×0、0 字节"的假会话）。
            val known = idx >= 0
            sessions = when {
                known -> sessions.toMutableList().also {
                    it[idx] = if (info.createdAtMs <= 0L) {
                        it[idx].copy(attached = info.attached)
                    } else {
                        info
                    }
                }
                info.createdAtMs <= 0L -> sessions
                else -> sessions + info
            }
            // ★ 新建会话的回信（2026-10-06 用户要的「新建会话」✓）：
            //   执行端建好之后回的**就是**这条 `SESSION_INFO` ✓ 沿用现有通路 ✓
            //   ⇒ 认出它、自动切过去 ✓（见 [maybeAdoptNewSession] ✓）
            //   ⚠️ 令牌**不在**这条事件里 ✗（协议侧 2026-10-06 确认：令牌永远不进事件批次 ✓
            //   不进 payload、不进日志、不进界面 ✓）—— 它由附着成功之后的 [syncTokenTable]
            //   从引擎那张表里导回来 ✓
            if (info.createdAtMs > 0L) maybeAdoptNewSession(info)
            if (info.id == attachTargetId && info.attached && info.createdAtMs <= 0L) {
                currentId = info.id
                attachBusy = false
                // 服务端确认了这条附着（`SESSION_OK`）⇒ 先看认领流程：
                //   如果这条正是认领的候选 ⇒ 认领成功（把它那一对固化，见其注释）；
                //   否则按普通附着固化一次 ✓ —— ⚠️ 但**必须手里有这次附着真正用的令牌** ✗
                //   （[attachTokenUsed] ✓）。没有就宁可不写：写错一份令牌，家就永远回不来了 ✓
                //   （真机缺陷第七次就是这么把家的令牌写成"本次连接的令牌"的 ✗）
                //
                // ★★ walk（认领 / 自愈）的「成功」**只认这一次 `SESSION_ATTACH` 的应答** ✗✗
                //   （2026-10-06 真机缺陷第十次 ✓）：必须同时满足三条 ——
                //     ① `info.id` == **当前正在试的那个候选**（[currentWalkId] ✓
                //        不是 `currentId`、更不是列表里的任何一条 ✗）；
                //     ② `attached` 为真 ✓；
                //     ③ 它是**应答那条桩**（`createdAtMs <= 0` ✓ 三字段的 `SESSION_OK` ✓）
                //        —— 列表行/单发的 `SESSION_INFO` 都带创建时间 ⇒ 一律不算 ✗。
                //   之前只写了 `info.id == currentId` ✗ ⇒ 一条**与这次附着无关**的事件
                //   （列表行、或者被脱附那条的残留 ✓）就能把候选判成"附上了" ✓
                //   真机后果：被拒的候选被写成了「家」，而它的令牌是脏的 ✓。
                val walkId = currentWalkId()
                when {
                    walkId.isNotBlank() && info.id == walkId && info.createdAtMs <= 0L ->
                        finishAdoptionSuccess(info.id, attachTokenUsed)
                    walkId.isNotBlank() ->
                        adoptLog(
                            "stage=walk ignore-ok id=${info.shortId} want=${shortId(walkId)} " +
                                "kind=${if (info.createdAtMs <= 0L) "session-ok" else "info-line"} " +
                                "reason=not-this-attach",
                        )
                    else -> rememberHome(info.id, attachTokenUsed)
                }
                // ★ 这一刻引擎刚收到带令牌的 `SESSION_OK` ⇒ 它那张表里**已经有这条会话的令牌了** ✓
                //   立刻导出来合并进本地那份 ✓（用户要求 3：表一变就落盘 ✓）
                //   新建会话那条路径就靠这一步把"新会话 → 它自己的令牌"持久化 ✓
                syncTokenTable()
                listNotice = appContext.getString(R.string.sess_attached, titleOf(info.id))
            } else if (info.id == currentId && !info.attached) {
                // 这条多半是 `SESSION_OK`（脱附的确认），也可能真是执行端单发的
                // 一条"没人附着"。两种都不该说"会话已经结束了"
                // （那只有 `SESSION_GONE` 才成立，见 [onSessionDetached]）。
                attachBusy = false
                listNotice = appContext.getString(R.string.sess_detached_ok)
            }
        }
    }

    /**
     * 会话回放（`SESSION_REPLAY`）—— 陷阱最集中的一条。
     *
     * 附着确认后的第一块数据重建终端。空帧只报告实际起点。
     */
    override fun onSessionReplay(id: String, seqStart: Long, bytes: ByteArray) {
        main.post {
            newAnyReply = true
            val explicitId = id.trim()
            val trackId = explicitId.ifBlank { currentId }

            // ② 定位标记：只记账 + 报"丢了一段"，不动屏幕
            if (bytes.isEmpty()) {
                val gap = seqStart
                if (gap > 0) {
                    listNotice = appContext.getString(R.string.sess_replay_gap, humanSize(gap))
                }
                adoptLog("stage=replay clear=skip reason=marker fed=$replayFedTotal")
                return@post
            }

            // ③ 第一块非空回放：清屏一次 + 报"取不回的那一段"
            val firstBlock = !replayStarted &&
                (attachTargetId.isBlank() || explicitId == attachTargetId)
            if (firstBlock) {
                pendingReplay.clear()
                replayStarted = true
                attachBusy = false
                if (seqStart == 0L) {
                    listNotice = appContext.getString(R.string.sess_attached, titleOf(trackId))
                }
            }

            val terminal = shell.terminal
            if (terminal == null) {
                // 终端页还没组合过（在连接页连上、自动附回立刻成功）→ 先攒着；
                // `onTerminalAttached` 会先 `resetEmulator()` 再喂（清屏那一步没丢）。
                pendingReplay.addLast(bytes)
                adoptLog(
                    "stage=replay id=${explicitId.ifEmpty { "none" }} seqStart=$seqStart bytes=${bytes.size} " +
                        "clear=${if (firstBlock) "take" else "skip"} fed=stashed term=none",
                )
                return@post
            }
            if (firstBlock) {
                // 协议 / 引擎约定：先复位仿真器（清屏 + 清解析残留）再喂回放；
                // 反了的话上一场的残留会和回放混在一起。
                terminal.resetEmulator()
            }
            terminal.appendRemoteBytes(bytes)
            replayFedTotal += bytes.size
            // 关键诊断：第一块回放的**头 96 字节**转义打出来 ✓
            //   —— 万一屏幕还是空的，这一行能立刻分辨"回放字节本身有问题"
            //   （以清屏序列开头 / 全是被 \r 覆盖的进度行 / 全是控制码 ✓）。
            //   ⚠️ 它是终端输出 ✓ 可能含用户命令的回显 ✓ 只在前 96 字节、只打一次 ✓
            //   并且跟着 [ADOPT_DIAG] 开关走 ✓（验收后关掉就没有了 ✓）。
            if (!replayHeadDumped) {
                replayHeadDumped = true
                adoptLog("stage=replay head=${escapeForLog(bytes, 96)}")
            }
            // 一行把三种可能分开（- 事件没到 / 到了被清掉 / 喂给了没上屏的对象）：
            //   id / seqStart / bytes  = 事件本身到了没有
            //   clear=take|skip        = 这次到底清没清屏（清屏在喂之前 ✓）
            //   term=live|stashed      = 喂给谁：live = 会话里那个仿真器 ✓ stashed = 先攒着 ✓
            //   view=attached|detached = 那个仿真器的 View 现在在不在界面树里 ✓
            adoptLog(
                "stage=replay id=${explicitId.ifEmpty { "none" }} seqStart=$seqStart bytes=${bytes.size} " +
                    "clear=${if (firstBlock) "take" else "skip"} fed=$replayFedTotal term=live " +
                    "view=${if (terminal.view.parent != null) "attached" else "detached"}",
            )
        }
    }

    override fun onSessionDetached(id: String) {
        main.post {
            sessions = sessions.filterNot { it.id == id }
            if (id == currentId) {
                currentId = ""
                replayStarted = false
                // 会话没了 ⇒ 这一对一起清（只清 id 会留下一份没用的令牌）
                shell.saveLastSession("", "")
                pendingReplay.clear()
                listNotice = appContext.getString(R.string.sess_gone, titleOf(id))
            }
        }
    }

    override fun onSessionError(operation: String, message: String) {
        main.post {
            main.removeCallbacks(listWatchdog)
            listBusy = false
            attachBusy = false
            newAnyReply = true
            // 新建会话被拒（身份不可用之类）⇒ 就在选择区里给一句人话 ✓
            // **不断开连接** ✗、不静默 ✗（用户明确要求 ✓）
            if (operation == ShellLinkSessionApi.OP_NEW) {
                newPending = false
                newBusy = false
                main.removeCallbacks(newWatchdog)
                newError = appContext.getString(R.string.sess_new_failed, message)
                adoptLog("stage=new failed msg=$message")
                return@post
            }
            // 附回失败 ⇒ 退回到"当前这条新会话"，绝不断开连接。
            // 2026-10-06 真机要求（那次事故里本机记的 id 已经被执行端清掉，
            // 每一次重连都拿它去撞一次 `no live session <id>`，白撞）。
            // 清掉那个死 id，下次重连不再撞，并且换一句用户看得懂的话：
            // 这条连接上本来就有执行端当场给你建的新会话，直接用就行。
            if (operation == ShellLinkSessionApi.OP_ATTACH) {
                val failedTarget = attachTargetId
                attachTargetId = ""
                // 认领流程里的候选被拒 ⇒ 这正是验证的意义（猜的那条被拒了）：
                // 不把它当错误报给用户，换下一个候选；如果被拒的正好是本机记着的那一对，
                // 说明它真的死了 ⇒ 顺手清掉（下次重连不再撞）。
                if (adoptWalking || healWalking) {
                    if (currentId.isNotEmpty() && currentId == shell.loadLastSessionId()) {
                        shell.saveLastSession("", "")
                    }
                    advanceAdoption()
                    return@post
                }
                val storedPair = shell.loadLastSessionId()
                // ★★ 自愈（2026-10-06 真机缺陷第九次 ✓）★★
                //
                // 判据**不能**用 `currentId == storedPair` ✗ —— 真机现场：
                // 重开 App 时 `currentId` 还是空的 ✓ 于是这一支整个走不到 ✓
                // ⇒ `last_session_id` 永远指着那条回不去的会话 ✓
                // ⇒ 每次重连都白撞一次 `rejected a bad attach token` ✓
                // ⇒ 用户看到的是"历史只剩正在执行的那点" ✓。
                // 现在改成看**这次失败的是不是"家"**（[attachTargetId] ✓）：
                // 是 ⇒ 无论 currentId 是什么状态都自愈 + 明确告知 ✓。
                if (storedPair.isNotBlank() && failedTarget == storedPair) {
                    fallbackAfterHomeUnreachable(reason = "rejected", detail = message)
                    return@post
                }
                // 附的不是本机记着的那一对（例如覆盖层里手点了一条别人的会话）
                // ⇒ 记录留着，但别把 currentId 停在那条没附上的会话上
                //   （停在那儿，下一次重连的自动附回就会去附它）。
                currentId = storedPair
            }
            listError = appContext.getString(R.string.sess_op_failed, operation, message)
        }
    }

    // -----------------------------------------------------------------------
    // 自动附回（握手成功时由 TerminalSession.onHandshakeDone 打过来）
    // -----------------------------------------------------------------------

    /**
     * 「家」附不上时的统一收尾 ✓（2026-10-06 真机缺陷第九次 ✓）。
     *
     * 两件事，**都要做** ✗：
     *   1. **自愈**：把「家」换成本次连接真正待着的那条（自动会话 ✓ 令牌就是本次握手令牌 ✓
     *      按现有规则写进 prefs 与字典 ✓）—— 绝不再让 `last_session_id` 指着一条
     *      永远回不去的会话 ✓（否则每次重连都白撞一次 `rejected a bad attach token` ✓）；
     *   2. **明确告知**：给一句用户看得懂的话（含旧 id 与新落的 id ✓），
     *      绝**不静默**退到新会话 ✗ —— 静默的后果就是用户觉得"我的历史没了" ✓。
     *
     * @param reason `no-token`（本机压根没有它的凭据 ⇒ 我们**没发**那次注定被拒的
     *   `ATTACH` ✓）/ `rejected`（发出去被执行端拒了 ✓ 会话没了或令牌不对 ✓）
     * @param detail 执行端原话（只进诊断日志 ✗ 不直接给用户看 ✓）
     */
    private fun fallbackAfterHomeUnreachable(reason: String, detail: String = "") {
        val deadHome = shell.loadLastSessionId()
        // 引擎槽位换回本次连接的令牌（下一步认领 / 附着新会话都要用它 ✓）
        currentId = ""
        replayStarted = false
        pendingReplay.clear()
        shell.saveLastSession("", "")
        runCatching { shell.currentLink()?.sessionImportToken(shell.loadAttachToken()) }
        listError = null
        // ★★ 先走一遍 walk ✓（2026-10-06 用户批的方案 ✓）★★
        //
        // 目的不是"随便找一条能用的"，而是**尽量把用户送回他上次待着的地方** ✓ ——
        // 直接落 own 的话，屏幕上只有一个空提示符、没有任何历史 ✗
        // 而用户报的原话就是「重新附着后看不见历史终端输出」✓
        // ⇒ 他看到的将是"问题没解决" ✓。
        // walk 的候选筛选与上限见 [startHealWalk] ✓（只挑有令牌的 ✓ 最多 3 条 ✓）；
        // 一条候选都没有、或者全败 ⇒ 才落 own ✓（[healFallbackToOwn] ✓）。
        // ⚠️ 家只在**真正附上之后**才更新 ✓（[finishAdoptionSuccess] 的 heal 分支 ✓）。
        startHealWalk(deadHome, reason)
    }

    /**
     * 每次握手成功（含自动重连）调一次。
     *
     * 为什么是这一刻：握手成功时 `TerminalSession.onHandshake` 刚做完
     * `terminal?.resetEmulator()` —— 屏幕是空的，本地"已知序号"也跟着作废，
     */
    fun onHandshake() {
        // 握完手才知道执行端的协议版本 ⇒ "能不能看会话"要在这里重判一次
        refreshApiAvailable()
        shell.terminal?.promptClampPaused = overlayOpen
        replayStarted = false
        attachBusy = false
        pendingReplay.clear()
        // ⚠️ 每一代连接都要把"上一次附着用的令牌"清掉 ✗ —— 留着它，下一代的某条事件
        //    就可能拿着**上一代**的令牌去固化这一代的家 ✓（真机缺陷第七次的半边 ✓）
        attachTokenUsed = ""
        attachTargetId = ""
        // 同一代连接里也把"在飞的操作"清零 ✓：握手之后从零开始记账 ✓
        // （否则上一代那条 attach 还"在飞"⇒ 这一代某次失败会被贴成"附着失败" ✗）
        runCatching { api.resetInFlight() }
        // ★★ 每次握手成功**都**拉一次列表（2026-10-06 真机验收后的简化）★★
        //   —— 不再用"有没有可附的会话 / 开关开着没有"来决定要不要认领 ✗：
        //   上一版就是这么写的，真机上整条认领链一次都没启动（连列表请求都没发出去）✓
        //   现在没有状态判断：只要协议可用就发 `SESSION_LIST`，然后一切由那份列表说话 ✓：
        //     * 哪条是**本机这条连接的自动会话**（`own = 1`，协议硬判据）
        //       ⇒ 更新 `own_session_id` / `own_session_token`；
        //     * 上次待着的那条（`last_session_id`）**还在不在**这份列表里
        //       ⇒ 在就附回它，不在就清掉过期记录、改用本次这条干净会话。
        //   上一次"认领失败要重试"与"执行端重启过、旧记录全失效"也就一并覆盖了。
        if (!api.available) {
            adoptLog(
                "stage=handshake skip=no-api connected=${shell.connected} " +
                    "proto=${shell.serverProtocolVersion} keepalive=${shell.serverKeepAlive}",
            )
            return
        }
        handshakeListPending = true
        // ★ 2026-10-06 追加（用户要求 ✓）：把本地存的**整张会话令牌表**导入引擎 ✓
        //   为什么必须在握手这一步 ✗：协议定了"每条新建的会话有它自己的附身令牌" ✓，
        //   而引擎那张同类表只在内存里、连接一断就没了 ✗ ⇒ 不导入的话，
        //   用户新建的那条会话杀掉 App 之后就附不回去了 ✓（验收判据就是这一条 ✓）。
        //   顺序也对得上：`TerminalSession.onHandshake` 刚导完**自动会话**那份令牌 ✓
        //   本方法是它之后的回调（`onHandshakeDone`）⇒ "那一步之后" ✓。
        importTokenTableToEngine()
        adoptLog(
            "stage=handshake list=sent last=${shell.loadLastSessionId().ifEmpty { "none" }} " +
                "own=${shell.loadOwnSessionId().ifEmpty { "none" }} switch=${shell.loadAutoAttachSession()} " +
                "tokens=${shell.sessionTokenCount()}",
        )
        refreshSessions()
    }

    /**
     * 本地令牌表 → 引擎（2026-10-06 用户追加 ✓）。
     *
     * 引擎入口还没落地时 [SessionApi.importTokenTable] 返回 false ⇒ 这里只打一行日志 ✓
     * **不影响任何别的东西** ✗（认领、附回、新建都不依赖它 ✓）。
     */
    private fun importTokenTableToEngine() {
        val table = shell.exportSessionTokens()
        if (table.isBlank()) {
            adoptLog("stage=tokens import=skip reason=empty-local")
            return
        }
        val ok = runCatching { api.importTokenTable(table) }.getOrDefault(false)
        adoptLog("stage=tokens import=${if (ok) "ok" else "not-wired"} rows=${shell.sessionTokenCount()}")
    }

    /**
     * 引擎那张表导出来 ⇒ 合并进本地表并落盘（2026-10-06 用户要求 3 ✓）。
     *
     * 什么时候调：
     *   * 新建会话**附着成功**之后（那一对 id/令牌就是这时确定下来的 ✓）
     *   * 认领 / 附回成功之后（同上 ✓）
     * 引擎入口没落地时 [SessionApi.exportTokenTable] 返回空串 ⇒ 这里什么都不做 ✓
     * —— 绝不拿空串覆盖本地那份 ✗（那就是把新会话的令牌全丢了 ✓）。
     */
    private fun syncTokenTable() {
        val exported = runCatching { api.exportTokenTable() }.getOrDefault("")
        if (exported.isBlank()) {
            adoptLog("stage=tokens export=not-wired rows=${shell.sessionTokenCount()}")
            return
        }
        shell.mergeSessionTokens(exported)
        adoptLog("stage=tokens export=merged rows=${shell.sessionTokenCount()}")
    }

    /**
     * 握手后那一份列表到手 ⇒ 认领 + 决定要不要附回（见 [onHandshake] 的注释）。
     *
     * 顺序是刻意的：
     *   1. 先用 `own = 1` 更新**本次连接**的那一对（每次握手都更新，不管之前有没有记录）；
     *   2. 再决定"要回到哪儿"：`last_session_id` 还在 ⇒ 附回它；
     *      不在（或本来就是空的）⇒ 记下本次这条干净会话。
     * 这样 `last_session_id` 的语义始终是"我上次待着的那个会话" —— 不会被本次的新会话
     * 覆盖掉（覆盖了就永远回不到上次那个，保活承诺作废）。
     */
    private fun onHandshakeList(items: List<SessionInfo>) {
        shell.restoreLegacySession(items)
        val own = items.firstOrNull { it.ownSession }
        val connToken = shell.loadAttachToken()
        if (own != null) {
            shell.saveOwnSessionId(own.id)
            shell.saveOwnSessionToken(connToken)
            // 令牌也进小字典：以后手动附这条会话时按 id 就能查到它自己那份
            if (connToken.isNotBlank()) shell.saveSessionToken(own.id, connToken)
        } else {
            // ⚠️ `own` 是**每条连接**的概念 ✗ ⇒ 这一份列表里没有它，就把上一轮留下的清掉 ✓
            //    （不清的话，"附回失败"那条路会拿一个上一轮的会话当成本次的干净会话 ✓ 错 ✓）
            shell.saveOwnSessionId("")
            shell.saveOwnSessionToken("")
        }

        val autoOn = shell.loadAutoAttachSession()
        val target = shell.loadLastSessionId()
        val targetAlive = target.isNotBlank() && items.any { it.id == target }
        var decided: String

        when {
            // ① 开关关着：不附回、不验证；只更新 own 那一对（家还是空的就先记 own，方便以后开起来）
            !autoOn -> {
                currentId = own?.id.orEmpty()
                if (target.isBlank() && own != null) {
                    // ⚠️ `currentId` 必须跟着改成 own ✗ —— 否则实时输出（空 id 的
                    //    SessionReplay ✓）会把归属算到**上一个家**头上 ✓（真机缺陷第七次 ✓）
                    currentId = own.id
                    rememberHome(own.id, connToken)
                    decided = "own=${own.id} (switch-off, home-was-empty)"
                } else {
                    decided = "skip=switch-off"
                }
            }
            // ② ★ 最高优先级：上次待着的那条会话**还活着** ⇒ 附回它。
            //    —— 2026-10-06 真机缺陷（第三次）：这一支原来排在 own 后面 ✗
            //    而 own 现在恒为 none（Rust 引擎还没把第 14 个字段带出来）
            //    ⇒ 每次都掉进兜底验证 ⇒ 把家换成了本次新建的会话
            //    ⇒ 上次那条攒着 991 字节 tick 的会话再也回不去 ✗。
            //    `last_session_id` 的语义就是"我要回到哪儿"，它必须排第一。
            targetAlive -> {
                decided = "attach=$target"
                attachInternal(target, auto = true)
            }
            // ③ 上次那条没了（或本来就没有）⇒ 认领 own 那条当家（own 是协议硬判据）
            own != null -> {
                if (target.isNotBlank()) {
                    shell.saveLastSession("", "")
                    // ★ 明确告知（2026-10-06 真机缺陷第九次 ✓）：这条分支就是"上次那条
                    //   已经不在列表里了"⇒ 家换成 own ✓ 而且**必须说一句** ✗ ——
                    //   静默换家，用户只会觉得"我的历史没了" ✓（终端里也说一句 ✓）
                    val notice = appContext.getString(
                        R.string.sess_home_healed,
                        titleOf(target),
                        titleOf(own.id),
                    )
                    listNotice = notice
                    shell.localNotice(notice)
                    decided = "own=${own.id} (stale-target-cleared)"
                } else {
                    decided = "own=${own.id}"
                }
                // ⚠️ 同①：`currentId` 与家**必须一起更新** ✗ —— 2026-10-06 真机缺陷第七次
                //    就是只写了家、忘了 `currentId` ✓ 于是紧随其后的实时输出（空 id ✓）
                //    又把家写回那条**已经没了的**旧会话 ✓ 还配上了本次连接的令牌 ✗✗
                //    ⇒ 下次重连 lastAlive=false ⇒ 连附都不试 ⇒ tick 会话永远回不来 ✓
                currentId = own.id
                rememberHome(own.id, connToken)
            }
            // ④ 既没有活着的旧家、也没有 own（引擎还没带出第 14 个字段）
            //    ⇒ 退回"启发式候选 + 附身验证"。
            //    ⚠️ 这条路**只认领 own 那一对，绝不碰 last** ✗ ——
            //    否则"上次待过的会话"会被遗忘，用户再也回不到那条攒着输出的旧会话
            //    （真机缺陷的后果正是它）。
            else -> {
                decided = "fallback=verify-walk"
                adoptWalking = true
                adoptRetried = false
                adoptCandidates = emptyList()
                adoptIndex = 0
                beginAdoptionWalk(items)
            }
        }
        adoptLog(
            "stage=list listed=${items.size} own=${own?.id ?: "none"} " +
                "last=${target.ifEmpty { "none" }} lastAlive=$targetAlive switch=$autoOn decided=$decided " +
                // 列表里每条会话的短 id / attached / own —— 一眼看出"旧家到底在不在列表里" ✓
                "items=[${items.joinToString(",") { "${it.shortId}:${if (it.attached) "A" else "-"}${if (it.ownSession) "O" else "-"}" }}] " +
                "current=${currentId.ifEmpty { "none" }}",
        )
    }

    /** 认领链上的一次性诊断（[ADOPT_DIAG] 关着时是空操作）。 */
    private fun adoptLog(message: String) {
        if (!ADOPT_DIAG) return
        android.util.Log.i(ADOPT_TAG, "BSH_ADOPT t=${System.currentTimeMillis()} $message")
    }

    // -----------------------------------------------------------------------
    // 历史输出（只读）—— 全部走现成的文件通道
    // -----------------------------------------------------------------------

    /** 正在看的执行端路径。 */
    var historyPath by mutableStateOf("")
        private set

    /** 显示标题（会话名称或路径）。 */
    var historyTitle by mutableStateOf("")
        private set

    /** 已经载入的文本（只读）。 */
    var historyText by mutableStateOf("")
        private set

    var historyBusy by mutableStateOf(false)
        private set
    var historyError by mutableStateOf<String?>(null)
        private set
    var historyNotice by mutableStateOf<String?>(null)
        private set

    /** 执行端报的文件总大小（还不知道 = 0）。 */
    var historyTotal by mutableLongStateOf(0L)
        private set

    /** 下一个要拉的偏移。 */
    var historyNextOffset by mutableLongStateOf(0L)
        private set

    /** 已经到文件末尾了（"加载更多"没意义了）。 */
    var historyAtEnd by mutableStateOf(false)
        private set

    /** 手输框的内容（会话 id，或执行端上的文件路径）—— 界面双向绑定。 */
    var historyQuery by mutableStateOf("")

    /** 载入一个会话的历史（`id` 走协议给的 `log_path` / 默认相对路径）。 */
    fun openHistory(id: String) {
        val path = logPathOf(id)
        historyTitle = titleOf(id)
        // 用户是在会话列表里点「看历史」的 —— 顺手切到历史页签（否则像没反应）
        overlayTab = TAB_HISTORY
        startLoad(path)
    }

    /**
     * 手输框那条路：会话 id 或执行端上的文件路径。
     *
     * 为什么要留这条路：`SESSION_LIST` 还没接上时（今天就是这样），
     * 只读回看照样应该能用 —— 它走的是现成的文件通道，和会话列表无关。
     * 填个路径就能看任意执行端文件（顺带把"日志目录到底在哪"变成可自查的）。
     */
    fun openHistoryQuery() {
        val text = historyQuery.trim()
        if (text.isEmpty()) {
            historyError = appContext.getString(R.string.sess_manual_empty)
            return
        }
        val asPath = text.contains('/')
        historyTitle = if (asPath) text else titleOf(text)
        startLoad(if (asPath) text else SessionInfo.DEFAULT_LOG_PATTERN.replace("%s", text))
    }

    /** 从头重新载入（同一个文件）。 */
    fun historyReload() {
        if (historyPath.isBlank()) return
        startLoad(historyPath)
    }

    /** 载入最新一段（大日志打开时直接看结尾）。 */
    fun historyLoadTail() {
        if (historyPath.isBlank()) return
        val offset = (historyTotal - SessionLogPuller.CHUNK).coerceAtLeast(0L)
        startLoad(historyPath, offset = offset)
    }

    /** 载入下一段（追加）。 */
    fun historyLoadMore() {
        if (historyPath.isBlank()) return
        if (historyAtEnd) {
            historyNotice = appContext.getString(R.string.sess_history_end)
            return
        }
        startLoad(historyPath, offset = historyNextOffset, append = true)
    }

    /** 取消正在进行的拉取（关覆盖层 / 断开时调）。 */
    fun historyStop() {
        main.removeCallbacks(fetchWatchdog)
        val p = puller
        puller = null
        p?.cancel()
        if (shell.btDownload === p) shell.btDownload = null
        shell.btFilePending = false
        historyBusy = false
        // ⚠️ 不要在这里 `decoder.reset()` —— "加载更多"是接着上一段拉的，
        // 上一段末尾可能正停在半个汉字上（那 1 到 3 个字节还攒在解码器里），
        // 清掉就会在那一条边界上多出一个替换字符。
        // 只有"从头载入"那一路才该重置（见 startLoad 里 append = false 的分支）。
    }

    private fun startLoad(path: String, offset: Long = 0L, append: Boolean = false) {
        val link = shell.currentLink()
        if (link == null || !shell.connected) {
            historyError = appContext.getString(R.string.sess_need_link)
            historyBusy = false
            return
        }
        if (shell.btDownload?.running == true) {
            historyError = appContext.getString(R.string.sess_file_busy)
            return
        }
        historyStop()
        historyPath = path
        historyBusy = true
        historyError = null
        historyNotice = null
        if (!append) {
            historyText = ""
            historyNextOffset = offset
            historyAtEnd = false
            historyTotal = 0L
            decoder.reset()
        }
        fetchOffset = offset
        val p = SessionLogPuller(main, collector)
        puller = p
        // 让 `TerminalSession.onFailure` 把"打不开文件"这类错误当场转过来
        // （否则只能等看门狗超时，用户要白等十几秒）
        shell.btFilePending = true
        shell.onBtFileFailure = { message -> p.fail(message) }
        if (!p.start(link, path, offset, SessionLogPuller.CHUNK)) {
            shell.btFilePending = false
            shell.onBtFileFailure = null
            puller = null
            historyBusy = false
            historyError = appContext.getString(R.string.sess_fetch_failed)
            return
        }
        shell.btDownload = p
        main.removeCallbacks(fetchWatchdog)
        main.postDelayed(fetchWatchdog, FETCH_TIMEOUT_MS)
    }

    private val collector = object : SessionLogPuller.Callback {
        override fun onLogTotal(total: Long) {
            historyTotal = total
        }

        override fun onLogChunk(bytes: ByteArray) {
            val text = decoder.decode(bytes)
            if (text.isEmpty()) return
            val room = HISTORY_MAX_CHARS - historyText.length
            if (room <= 0) {
                historyNotice = appContext.getString(R.string.sess_window_full, HISTORY_MAX_CHARS.toString())
                return
            }
            historyText += if (text.length <= room) text else text.substring(0, room)
            if (text.length > room) {
                historyNotice = appContext.getString(R.string.sess_window_full, HISTORY_MAX_CHARS.toString())
            }
        }

        override fun onLogDone(error: String?) = finishLoad(error)
    }

    private fun finishLoad(error: String?) {
        main.removeCallbacks(fetchWatchdog)
        val p = puller
        puller = null
        if (shell.btDownload === p) shell.btDownload = null
        shell.btFilePending = false
        shell.onBtFileFailure = null
        historyBusy = false
        val got = p?.received ?: 0L
        historyNextOffset = fetchOffset + got
        if (error != null) {
            historyError = error
            return
        }
        val total = historyTotal
        historyAtEnd = got <= 0L || (total > 0L && historyNextOffset >= total)
        historyNotice = when {
            historyText.isEmpty() -> appContext.getString(R.string.sess_history_empty)
            historyAtEnd -> appContext.getString(R.string.sess_history_end)
            else -> appContext.getString(
                R.string.sess_history_more,
                humanSize((total - historyNextOffset).coerceAtLeast(0L)),
            )
        }
    }

    private val fetchWatchdog = Runnable {
        val p = puller
        if (p == null) return@Runnable
        // 半开连接是真实存在的（对端被杀/走远时本端收不到 EOF）——
        // 传输页那条列目录看门狗就是为它加的，这里同理。
        p.fail(appContext.getString(R.string.sess_fetch_timeout, (FETCH_TIMEOUT_MS / 1000).toInt()))
    }

    private val listWatchdog = Runnable {
        if (!listBusy) return@Runnable
        listBusy = false
        listError = appContext.getString(R.string.sess_list_timeout, (LIST_TIMEOUT_MS / 1000).toInt())
    }

    private val clearWatch = object : Runnable {
        override fun run() {
            val up = clearUpload ?: return
            if (up.running) {
                if (++clearTicks > CLEAR_MAX_TICKS) {
                    clearUpload = null
                    clearTicks = 0
                    listError = appContext.getString(R.string.sess_clear_timeout)
                    return
                }
                main.postDelayed(this, CLEAR_POLL_MS)
                return
            }
            val err = up.error
            clearUpload = null
            clearTicks = 0
            listError = err
            if (err == null) listNotice = appContext.getString(R.string.sess_clear_done)
        }
    }

    private var puller: SessionLogPuller? = null
    private var clearUpload: BluetoothUpload? = null
    private var clearTicks = 0
    private var fetchOffset = 0L
    private val decoder = LogTextDecoder()
    private val pendingReplay = ArrayDeque<ByteArray>()

    /** 这次附着的第一块非空回放到了没有（清屏只做一次，见 [onSessionReplay]）。 */
    private var replayStarted = false

    /** 这次附着实际用了哪份令牌（按目标会话选的，用来在成功之后固化那一对）。 */
    private var attachTokenUsed = ""

    /**
     * **最近一次 `SESSION_ATTACH` 的目标 id** ✓（2026-10-06 真机缺陷第九次 ✓）。
     *
     * 为什么不能拿 `currentId` 顶替它 ✗：真机现场是"重开 App 之后 `currentId` 还是空的" ✓
     * 于是"失败的是不是本机记着的那条"这个判断整个走不到 ✓ ⇒ 家永远不自愈 ✓。
     * 用"这次请求打的是谁"来判，就没有这个空窗 ✓（见 [fallbackAfterHomeUnreachable] ✓）。
     */
    private var attachTargetId = ""

    /** 回放一共喂进仿真器多少字节（诊断用，见 [onSessionReplay] 的日志）。 */
    private var replayFedTotal = 0

    /** 第一块回放的头部是否已经打过（只打一次 ✓ 见 [onSessionReplay] ✓）。 */
    private var replayHeadDumped = false

    /** 还在等"新建会话"的回信（`SESSION_INFO` ✓ 见 [confirmNewSession] ✓）。 */
    private var newPending = false

    /** 发起新建**之前**已经有哪些会话 —— 用来认出新出现的那条 ✓（见 [fallbackFindNewSession] ✓）。 */
    private var newBeforeIds: Set<String> = emptySet()

    /** 等回信的看门狗：到点还没消息就刷新列表，用"新出现的那条"兜底 ✓。 */
    private val newWatchdog = Runnable {
        if (!newPending) return@Runnable
        adoptLog("stage=new watchdog refresh")
        refreshSessions()
    }

    /**
     * 发 `SESSION_NEW` 那一刻的"已收字节数" ✓ —— 断开时用它判断"到底收到过应答没有" ✓
     * （见 [onConnectionChanged] 里那段 EOF 翻译 ✓）。
     */
    private var reqSeqAtNew = 0L

    /** 这一轮新建**收到过任何会话侧消息**没有（收到过就绝不把 EOF 说成"不支持"✓）。 */
    private var newAnyReply = false

    /** 把字节转义成一行可读文本（诊断用 ✓ 见 [onSessionReplay] ✓）。 */
    private fun escapeForLog(bytes: ByteArray, limit: Int): String {
        val sb = StringBuilder()
        for (i in 0 until minOf(bytes.size, limit)) {
            val c = bytes[i].toInt() and 0xFF
            when (c) {
                0x1B -> sb.append("<ESC>")
                0x0D -> sb.append("<CR>")
                0x0A -> sb.append("<LF>")
                0x09 -> sb.append("<TAB>")
                else -> if (c in 0x20..0x7E) sb.append(c.toChar()) else sb.append('<').append("%02X".format(c)).append('>')
            }
        }
        if (bytes.size > limit) sb.append("...(").append(bytes.size).append("B total)")
        return sb.toString()
    }

    /** 认领（"本机这次的新会话"）用的候选队列与游标 —— 见 [beginAdoption]。 */
    private var adoptCandidates: List<SessionInfo> = emptyList()
    private var adoptIndex = 0

    /** 认领是否正在走"逐条附身验证"（见 [beginAdoption]）。 */
    private var adoptWalking = false

    /**
     * **自愈**是否正在走"逐条附身验证"（见 [startHealWalk] ✓ 2026-10-06 用户批的方案 ✓）。
     *
     * 与 [adoptWalking] 共用候选队列 / 游标 / 看门狗 ✓ 但**语义不同** ✗：
     *   * 认领 walk：猜"哪条是本机的" ⇒ 成功只写 own 那一对 ✓ 绝不写家 ✗；
     *   * 自愈 walk：要把用户送回**上次待着的地方**（所以候选必须有令牌、优先历史多的 ✓）
     *     ⇒ 成功就把家写成它 ✓，全败才落 own ✓。
     */
    private var healWalking = false

    /** 自愈 walk 正在处理的"回不去的那条家"（提示里要写它 ✓）。 */
    private var healDeadHome = ""

    /** 握手后那一份 `SESSION_LIST` 还在路上（到了就认领 + 决定要不要附回）。 */
    private var handshakeListPending = false

    /** 认领只重试一次（列表可能抢在会话注册前面到）。 */
    private var adoptRetried = false

    /** 一个候选等这么久没结果就换下一个（半开连接 / 执行端不吭声都在这儿兜住）。 */
    private val adoptWatchdog = Runnable {
        if (adoptWalking || healWalking) advanceAdoption()
    }

    /** 上一次 `onConnectionChanged` 是不是"连着"（用来分辨"真断了"和"第一次组合"）。 */
    private var wasConnected = false

    /** 短 id：列表和提示里都只用这 8 位（完整 id 太长，56 列的屏幕上会把行挤爆）。 */
    private fun shortId(id: String): String =
        if (id.length <= SHORT_ID_LEN) id else id.take(SHORT_ID_LEN)

    private fun humanSize(bytes: Long): String = RateEstimator.humanSize(bytes)

    companion object {
        /** 覆盖层两块（界面拿它当页签下标）。 */
        const val TAB_LIVE = 0
        const val TAB_HISTORY = 1

        private const val SHORT_ID_LEN = 8

        /** 一次拉取等多久算"对端没回话"（半开连接）。 */
        const val FETCH_TIMEOUT_MS = 15_000L

        /** 会话列表等多久。 */
        const val LIST_TIMEOUT_MS = 10_000L

        /** 清理日志时轮询上传状态的间隔与次数上限（约 8 秒）。 */
        const val CLEAR_POLL_MS = 100L
        const val CLEAR_MAX_TICKS = 80

        /**
         * 只读页最多留多少字符。
         *
         * 200 万字符约 4 MB 内存（UTF-16），再往上就有把低端机拖垮的风险。
         * 到顶不静默丢：界面会说明"显示窗口已到上限"并提供
         * 「最新一段」/「从头载入」（用户要的是"不设上限的保留策略"，
         * 那是执行端的事；客户端只做"看得见的那一屏"）。
         */
        const val HISTORY_MAX_CHARS = 2_000_000

        /** 截断用的空文件（在应用缓存里，不占用户存储）。 */
        const val EMPTY_UPLOAD_NAME = "bsh-session-clear.tmp"

        /** 认领本机会话时，"列表空"就等这么久再拉一次（会话注册可能刚抢在前面）。 */
        const val ADOPT_RETRY_MS = 800L

        /** 认领最多验几条候选（按 own / attached / 最新排序取前几条）。 */
        const val ADOPT_MAX_CANDIDATES = 3

        /**
         * 自愈 walk 最多试几条 ✓（用户要求第 2 条：别把自愈拖成一条长延迟 ✓）。
         *
         * 候选按"日志字节数从多到少"排 ✓ ⇒ 前三条就是"最可能装着用户历史"的那三条 ✓。
         */
        const val HEAL_MAX_CANDIDATES = 3

        /**
         * 自愈 walk 一条候选等多久（比认领的 6 秒短 ✗ —— 用户明确要求自愈别拖 ✓）。
         *
         * 2.5 秒：正常一次 `ATTACH` + `SESSION_OK` 是几十毫秒 ✓；
         * 三条全超时也就 7.5 秒封顶 ✓ 而"家是好的"那条路完全不经过这里 ✓。
         */
        const val HEAL_ATTEMPT_TIMEOUT_MS = 2500L

        /** 一条候选等这么久没有 `SESSION_OK` / 回放 ⇒ 判它不算数，换下一条。 */
        const val ADOPT_ATTEMPT_TIMEOUT_MS = 6000L

        // ---- 新建会话（2026-10-06 ✓）----

        /**
         * 等"新建"回信等多久（超时就刷新一次列表兜底 ✓ 见 [confirmNewSession] ✓）。
         *
         * 8 秒：正常一次 `SESSION_NEW` + 建 PTY + 回 `SESSION_INFO` 是几十毫秒 ✓；
         * 慢链路 / 执行端正忙时给足余量 ✓ 而用户也不会等太久 ✓。
         */
        const val NEW_TIMEOUT_MS = 8000L

        /** 新会话尺寸的默认值与允许范围（界面输入会被夹到这里面 ✓）。 */
        const val DEFAULT_COLS = 80
        const val DEFAULT_ROWS = 24

        /** 列数下限（再窄就不是终端了）/ 上限（防手滑输入 100000 撑爆执行端 ✓）。 */
        const val MIN_COLS = 20
        const val MAX_COLS = 500

        /** 行数下限 / 上限（同理 ✓）。 */
        const val MIN_ROWS = 5
        const val MAX_ROWS = 300

        /**
         * 认领链的**一次性诊断**（2026-10-06 两轮真机排障用过，现在是关的 ✓）。
         *
         * 打开之后每次握手会在 logcat 打几行（tag `BshAdopt`，消息以 `BSH_ADOPT` 开头）：
         *   1. `stage=handshake ...` —— 走到没走到、协议可用不可用、要不要发列表；
         *   2. `stage=list ...`      —— 列表几条、own 命中哪条、上次那条还在不在、最后决定做什么，
         *      外加 `items=[短id:attached/own,...]`（旧家到底在不在列表里，一眼可见 ✓）
         *      与 `current=<当前归属>`；
         *   3. `stage=attach ...`    —— 这次附着是谁、令牌来自字典还是本次连接（`tok=map|conn` ✓）；
         *   4. `stage=replay ...`    —— 回放事件到了没有、清没清屏、喂了多少、喂给谁、View 在不在树上，
         *      外加第一块回放的 `head=<头 96 字节转义>`（能分辨"回放字节本身画不出东西"）；
         *   5. `stage=pair ... skip` / `stage=replay home=skip ...` —— 该写盘却**故意没写**的情况。
         * 抓法：`adb logcat -s BshAdopt`（或者按 `BSH_ADOPT` 过滤）。
         *
         * ## 它定死过的两条真机缺陷（以后再出问题，先开这个开关 ✓）
         *
         * * **第六次**：横幅那次本地清屏把刚补喂进去的回放擦掉了 ——
         *   时间线 `t=761 补喂 → t=825 横幅清屏 → t=849 之后的回放块全是 clear=skip`，
         *   没有任何步骤把回放画回来 ✓（修法：屏幕有内容时横幅只追加、绝不清屏 ✓）
         * * **第七次**（最隐蔽的一条，两个症状一个根因）：**实时转发与附着回放共用同一条
         *   `SessionReplay` 通道** ✗ —— 实时转发时引擎没有"附着的会话"，事件里的 id 是**空串** ✓。
         *   当时 `onSessionReplay` 用 `id.ifBlank { currentId }` 猜归属，而认领分支写家时
         *   **忘了同步 `currentId`** ✓ ⇒ 每一条实时输出都把家覆盖回**那条已经没了的旧会话** ✓
         *   还配上"本次连接的令牌" ✗ ⇒ 症状一是 prefs 里出现"旧 id 配新令牌"（下次附身必被拒 ✓），
         *   症状二是下次重连 `lastAlive=false` ⇒ 连 ATTACH 都不试 ⇒ 断线期间的输出永远回不来 ✓。
         *   修法：**只有明确的会话 id 才写盘** ✓、固化时只用这次附身真正用的令牌 ✓、
         *   认领写家时**同时**同步 `currentId` ✓、成对写入**全有或全无** ✓。
         *
         * ⚠️ **2026-10-06 验收通过后已置 false** ✗ —— 产物里不留诊断日志 ✓
         * 以后再排障：把这一处与 `TerminalSession.BANNER_DIAG` **两处一起**改成 true ✓。
         */
        const val ADOPT_DIAG = false
        const val ADOPT_TAG = "BshAdopt"
    }
}
