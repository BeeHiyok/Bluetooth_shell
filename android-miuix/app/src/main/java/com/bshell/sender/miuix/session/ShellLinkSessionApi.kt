package com.bshell.sender.miuix.session

import android.os.Handler
import android.os.Looper
import com.bshell.sender.ShellEvent
import com.bshell.sender.ShellLink

/**
 * [SessionApi] 的**真实现**：把界面那一层接到 `ShellLink` 的会话保活（协议 v2）上。
 *
 * ```
 *   界面 SessionCenter ──► SessionApi（本类）──► ShellLink.sessionList/Attach/Detach/Kill/ClearLog
 *                       ◄── Listener ◄── ShellLink.Listener.onSessionInfo/Replay/Gone
 * ```
 *
 * ## 为什么放在这里（`miuix/session/`）而不是共享目录 ✗
 *
 * 共享目录（`bsh_miuix/android/app/src/main/java`）是**两个客户端共用**的 ✓ ——
 * 原版（View/XML 那个）**没有** `com.bshell.sender.miuix.*` 这些类 ✗，
 * 把本类放过去会让原版编译不过 ✓。所以它只能待在 -m 这棵树里 ✓。
 *
 * ## 三个必须踩住的坑（真机上分别表现为"一片空白"和"1970 年"）
 *
 * ① **时间单位**：`SESSION_INFO` 里的 `created_at` / `last_activity` 是 **Unix 秒** ✓
 *    而 [SessionInfo] 的字段是**毫秒** ✓ —— 不乘 1000 界面就显示 1970 年 ✓
 *    （见 [secondsToMillis] ✓）
 *
 * ② **`KIND_SESSION_INFO` 有两种形状** ✓：
 *    * `SESSION_LIST` 应答：第一行 `boot=…` ✓ 之后每个会话一行（13 个字段 ✓）
 *    * `SESSION_OK`（附着 / 脱附 / 结束的确认）：**单行** `id \t next_seq \t attached`
 *      ✓ 而且这一条的 `code` 是 **attached 位**，不是会话个数 ✓
 *
 *    ⚠️ 判别**不能**只看"第一个字段是不是 32 位十六进制 id" ✗ —— 两种形状的第一个
 *    字段**都是**会话 id（`SESSION_OK` 的第一个字段也是它 ✓）。真正的判据是**字段个数**
 *    （13 vs 3 ✓），我再加两道保险：id 形状 + `attached` 字段必须恰好是 `0`/`1` ✓
 *    （一条被截断的 13 字段行恰好剩 3 个字段时，第三个字段是 `last_activity` 秒数 ✓
 *    几乎不可能是 `0`/`1` ✓ ⇒ 不会被误判成 `SESSION_OK` ✓）。
 *
 * ③ **`SESSION_REPLAY` 里没有会话 id** ✗：引擎那条事件的 `id` 是**信封关联 id**
 *    （会话类消息恒为 0 ✓），`ShellLink` 用 `attachedSessionId` 补上 ✓ ⇒
 *    **未附着 / 刚重连**时这里拿到的会话 id 会是**空串** ✓。
 *    所以本类**原样转发** ✓，由 [SessionCenter] 决定"空 id 时用本地记着的那个" ✓
 *    （`SessionCenter.onSessionReplay` 的注释里写着这条 ✓）。
 *
 * ## 线程
 *
 * `ShellLink` 的回调来自**读循环线程** ✗（和文件事件一条规矩 ✓）——
 * 本类在入口处一律 `main.post` ✓，所以上层（`SessionCenter`）拿到的永远是主线程回调 ✓。
 *
 * ## 令牌
 *
 * 附身令牌**一个字节都不经过这里** ✓：它在 `HelloOk` 之后就留在 Rust 引擎内部 ✓
 * （`SESSION_ATTACH` 由引擎自己带上 ✓）。跨进程持久化那一对 JNI
 * （`nativeSessionExportToken` / `nativeSessionImportToken`）由上级另行接线 ✓ ——
 * 本类不碰、也不记日志 ✓。
 */
class ShellLinkSessionApi(private val shell: TerminalSession) : SessionApi {

    private val main = Handler(Looper.getMainLooper())

    private var listener: SessionApi.Listener? = null

    /** 最近一条会话命令的名字，只用来给失败信息当标签（`attach` / `kill` …）。 */
    private var lastOp: String = OP_SESSION

    /**
     * 协议侧到底能不能用会话保活。
     *
     * **不写死 true** ✗（写死的话，一台协议 v1 的执行端会被界面说成"能看会话" ✓
     * 然后列表永远是空的 ✓ —— 那是骗用户 ✗）。判据：
     *   * 链路在（`connected` = 握过手 ✓）
     *   * 且 ① 执行端授予的协议版本 ≥ 2（`HelloOk` 摘要里的 `version=` ✓
     *     由 `TerminalSession.serverProtocolVersion` 解析后给出 ✓）
     *     或 ② 摘要里明确写了 `keepalive=1` ✓
     */
    override val available: Boolean
        get() {
            val link = shell.currentLink() ?: return false
            if (!link.connected) return false
            if (shell.serverProtocolVersion >= SESSION_PROTOCOL_VERSION) return true
            return shell.serverKeepAlive
        }

    override fun setListener(listener: SessionApi.Listener?) {
        this.listener = listener
    }

    // -----------------------------------------------------------------------
    // 界面 → 执行端
    // -----------------------------------------------------------------------

    override fun listSessions(): Boolean = send(OP_LIST) { it.sessionList() }

    override fun attach(id: String, fromSeq: Long): Boolean =
        send(OP_ATTACH) { it.sessionAttach(id, fromSeq) }

    override fun detach(id: String): Boolean = send(OP_DETACH) { it.sessionDetach(id) }

    override fun kill(id: String): Boolean = send(OP_KILL) { it.sessionKill(id) }

    override fun clearLog(id: String): Boolean = send(OP_CLEAR) { it.sessionClearLog(id) }

    /**
     * 新建会话（2026-10-06 用户要的 ✓）。
     *
     * 共享侧的两个声明已经落地 ✓（不是本目录、由 `syncSharedClientSources` 同步进来 ✓）：
     * ```kotlin
     * // BshNative.kt
     * external fun nativeSessionNew(handle: Long, cols: Int, rows: Int, elevate: Int, open: Int): Int
     * // ShellLink.kt
     * fun sessionNew(cols: Int, rows: Int, elevate: Int, open: Boolean): Boolean =
     *     sessionSend("sessionNew") { h -> BshNative.nativeSessionNew(h, cols, rows, elevate, if (open) 1 else 0) }
     * ```
     * `sessionSend` 自带两道闸 ✓：没握手、或这台执行端不支持保活 ⇒ 直接 false ⇒
     * 这里给 [SessionApi.CreateResult.FAILED]（界面那句"请求发不出去"✓）；
     * 排进去了它会自己 `flushPending` ✓ 并在日志里打 `BSH_SESSION sessionNew rc=…` ✓。
     *
     * ⚠️ 若执行端是「v2 但还不认识这一类消息」的版本，对端解码器遇到未知 kind 会**直接断开** ✓
     * ⇒ 我们看到的会是连接 EOF、而不是一句错误 ✓ 那个组合由
     * `SessionCenter.onConnectionChanged` 翻译成"这台执行端不支持新建会话" ✓
     * （**只在**"刚发完、一个应答都没收到就 EOF"这一种组合下翻译 ✓）。
     *
     * ★ 2026-10-07（用户要求：凭据可选、创建时选）★ `open` 直接透传给引擎 ✓
     * （引擎把它编进 `SESSION_NEW` 的追加字段 ✓ 见 `Engine::session_new` ✓）。
     */
    override fun createSession(
        cols: Int,
        rows: Int,
        elevate: Int,
        open: Boolean,
    ): SessionApi.CreateResult =
        if (send(OP_NEW) { it.sessionNew(cols, rows, elevate, open) }) {
            SessionApi.CreateResult.QUEUED
        } else {
            SessionApi.CreateResult.FAILED
        }

    /**
     * 改名走协议（`SESSION_RENAME` ✓ 2026-10-06 协议新增 ✓）—— 名字跟着会话走 ✓。
     *
     * 共享侧两处声明**已经落地** ✓（`BshNative.nativeSessionRename` +
     * `ShellLink.sessionRename` ✓ 由 `syncSharedClientSources` 同步进来 ✓）⇒
     * 这里就是真调用 ✓。
     *
     * 结果三种 ✓：[SessionApi.RenameResult.QUEUED] = 已排进发送队列（真正成功与否
     * 看执行端回的那条 `SESSION_INFO` ✓ 列表以它为准刷新 ✓）；
     * [SessionApi.RenameResult.FAILED] = 没排进去（没握手 / 这台执行端不支持保活 ✓）。
     *
     * ⚠️ **老执行端**（不认识 0x79 的那一版）会直接断开 ✗ ⇒ 界面**退回本地改名** ✓
     * 并且**如实说明"名字只存在本机"** ✓ —— 对用户来说是同一个事实：对方看不到 ✓。
     */
    override fun renameSession(id: String, name: String): SessionApi.RenameResult =
        if (send(OP_RENAME) { it.sessionRename(id, name) }) {
            SessionApi.RenameResult.QUEUED
        } else {
            SessionApi.RenameResult.FAILED
        }

    /**
     * 整张会话令牌表 → 引擎（2026-10-06 用户追加 ✓ **现已接通** ✓）。
     *
     * 共享侧两处声明已经落地 ✓（`BshNative.nativeSessionTokenTableExport/Import` +
     * `ShellLink.sessionTokenTableExport/Import` ✓ 由 `syncSharedClientSources` 同步进来 ✓）。
     *
     * **时序是硬要求** ✗：导入必须在**握手之后、第一次 `session_attach` 之前** ✓ ——
     * 表的键是执行端下发的会话 id ✓ 晚于 attach 就白导了 ✓。
     * 现在的接入点正好在那儿 ✓：`TerminalSession.onHandshake` 导完自动会话令牌 ⇒
     * `SessionCenter.onHandshake` 立刻整张导入 ⇒ 之后才拉列表、才可能 attach ✓。
     *
     * 引擎语义 ✓：合并、同 id 覆盖、**绝不清空已有的**（握手时引擎里已经装了本次连接的令牌 ✓
     * 清空就等于把它冲掉 ✗）、坏行逐行跳过、`>= 0` 是收下的条数、`-1` = 句柄无效 ✓。
     */
    override fun importTokenTable(table: String): Boolean =
        runCatching { shell.currentLink()?.sessionTokenTableImport(table) ?: -1 }
            .getOrDefault(-1) >= 0

    /**
     * 引擎那张表导出来 ✓（2026-10-06 用户追加 ✓ **现已接通** ✓）。
     *
     * **空串不是错误** ✗：句柄无效、或者表为空，都是空串 ✓ 调用方
     * （`SessionCenter.syncTokenTable`）对空串什么都不做 ✓ ——
     * 绝不能拿空串去覆盖本地那份 ✓（那就是把新会话的令牌全丢了 ✗）。
     */
    override fun exportTokenTable(): String =
        runCatching { shell.currentLink()?.sessionTokenTableExport() ?: "" }.getOrDefault("")

    /**
     * 几条命令共用的外壳。
     *
     * `ShellLink` 自己已经判过闸（没握手 / 引擎不支持 ⇒ 返回 false ✓）——
     * **不吞返回值** ✗：吞了界面就会一直等一个不会来的回复 ✓（`requestFileList` 踩过 ✓）。
     *
     * 顺带把 `sessionOpPending` 立起来 ✓：`Failure` 事件里**没有**"这是哪条命令的失败" ✗
     * 只能靠发起方自己标记 ✓（和 `copyPending` 一个套路 ✓）⇒ 失败才会出现在覆盖层里 ✓，
     * 而不是只写进终端（用户人在覆盖层里，看不见终端那行 ✗）。
     *
     * ★ 另外记一条**在飞计数** ✗（2026-10-06 真机缺陷第十一次 ✓）：
     *   `lastOp` 只记"最近一次**发起**的" ✓ 后台动作（例如列表）会把正在等的 ATTACH 身份抢走 ✗
     *   ⇒ 失败被贴成 `list` ⇒ 上层那条按 operation 分的分支走不到 ✓。
     *   在飞计数在 [send] 排进队列时 +1 ✓、在该操作拿到结果（成功或失败）时 −1 ✓、
     *   断线时由 [resetInFlight] 全部清零 ✓。
     */
    private fun send(op: String, call: (ShellLink) -> Boolean): Boolean {
        val link = shell.currentLink() ?: return false
        lastOp = op
        shell.sessionOpPending = true
        val ok = runCatching { call(link) }.getOrDefault(false)
        if (ok) {
            inFlight[op] = (inFlight[op] ?: 0) + 1
        } else {
            shell.sessionOpPending = false
        }
        return ok
    }

    /**
     * 失败该贴给哪条操作 —— 按"**当前在飞**"挑，一个都不在飞才退回 [lastOp] ✓。
     *
     * 优先级 `attach > new > kill > clearLog > detach > rename > list`（用户定的 ✓）：
     *   错误最可能属于"用户 / 流程正在等结果"的那条 ✓
     *   而列表是后台动作 ✓ 不该抢走 attach 的身份 ✗（真机现场就是这么被抢走的 ✓）。
     */
    private fun attributeFailureOp(): String? =
        FAILURE_OP_PRIORITY.firstOrNull { (inFlight[it] ?: 0) > 0 }

    private fun decrementInFlight(op: String) {
        val n = inFlight[op] ?: return
        if (n <= 1) inFlight.remove(op) else inFlight[op] = n - 1
    }

    /**
     * 断线 ⇒ 在飞的全部清零 ✓（那条链路上不会再有结果回来了 ✗）。
     *
     * 由 `SessionCenter` 在链路断开与每次握手时调 ✓（见接口上的 [SessionApi.resetInFlight] ✓）。
     */
    override fun resetInFlight() {
        inFlight.clear()
    }

    /**
     * **协议级错误 / 未授权失败**该不该算成"某条会话操作的失败" ✓
     * （2026-10-06 真机缺陷第十二、十三次 ✓）。
     *
     * 为什么需要它 ✗：执行端拒绝一次附着时，回来的错误走的是**两条不经过会话失败通路**
     * 的分支 —— 协议级 `Message::Error` ⇒ `TerminalSession.onProtocolError` ✓；
     * `UNAUTHORIZED` ⇒ `TerminalSession.onFailure` 里那个 `if`（以前到此就结束 ✓）。
     * 两处都不接的话，在飞记账 / 失败归属 / 认领推进一个字节都跑不到 ✓
     * ⇒ walk 只能干等超时（真机 2.503 秒一条 ✓）。
     *
     * ★ **唯一的例外是列表** ✗（用户 2026-10-06 判定 ✓）：
     *   `list` 请求**不带会话令牌** ⇒ 它被拒只可能是**连接级**的
     *   （典型：握手成功后第一发列表就被判 UNAUTHORIZED ✓）
     *   ⇒ 这时**不认领**：返回 null ✓ 交回调用方打原来那句"token 错误：服务端拒绝了
     *   这次连接" ✓ 而且**绝不**把它报成会话失败 ✗（否则列表失败会去推进 walk ✓ 那是错的 ✓）。
     *   其余六条（`attach` / `newSession` / `kill` / `clearLog` / `detach` / `rename`）
     *   **都要带那条会话自己的令牌** ✓ 令牌不对就会被回 Unauthorized ✓ ⇒ 一律认领 ✓ ——
     *   否则用户在覆盖层里点「结束」或「改名」撞上脏令牌时，会看到"连接被拒"这种
     *   **更严重的误导** ✓（他会跑去设置页改 token ✓）。
     *
     * 一个都不在飞 ⇒ 返回 null ✓（真·连接级 / 纯协议错误 ✓）。
     */
    fun claimProtocolError(stage: String, message: String): String? {
        val op = attributeFailureOp()
        val claim = op != null && op != OP_LIST
        // 归属与结论打在**同一行**里 ✓（tag 与开关跟 `SessionCenter.ADOPT_DIAG` ✓）——
        // 真机上一眼看出走的是哪一支 ✓（列表不认领时就是 `op=list claimed=no` ✓）
        if (SessionCenter.ADOPT_DIAG) {
            android.util.Log.i(
                TerminalSession.BANNER_TAG,
                "BSH_ADOPT t=${System.currentTimeMillis()} stage=$stage " +
                    "op=${op ?: "none"} claimed=${if (claim) "yes" else "no"} msg=$message",
            )
        }
        if (op == null) return null
        // 这条结果就是那条操作的 ✓ 账要平（列表也一样减：它确实有结果回来了 ✓）
        decrementInFlight(op)
        if (!claim) return null
        main.post { listener?.onSessionError(op, message) }
        return op
    }

    // -----------------------------------------------------------------------
    // 执行端 → 界面（由 `TerminalSession` 从 `ShellLink.Listener` 转发进来 ✓）
    //
    // ⚠️ 这三个入口**可能来自读循环线程** ✗ ⇒ 一律先回主线程 ✓
    // -----------------------------------------------------------------------

    fun onSessionInfo(count: Int, text: String) {
        main.post { dispatchSessionInfo(count, text) }
    }

    fun onSessionReplay(sessionId: String, seqStart: Long, bytes: ByteArray) {
        // ⚠️ 陷阱③：`sessionId` 在未附着 / 刚重连时可能是**空串** ✓ 原样转发 ✓
        main.post { listener?.onSessionReplay(sessionId, seqStart, bytes) }
    }

    fun onSessionGone(sessionId: String) {
        // 对上 [SessionApi.Listener] 的名字：那边叫 `onSessionDetached` ✓
        // （`SESSION_GONE` = 会话**没了** ✓ 不只是"脱附" ✓ —— 语义见那个接口的注释 ✓）
        main.post { listener?.onSessionDetached(sessionId) }
    }

    /** 会话命令失败（由 `TerminalSession.onFailure` 按 `sessionOpPending` 转过来 ✓）。 */
    fun onSessionFailure(message: String) {
        // ★ 失败要贴给**正在飞的那条操作** ✗（2026-10-06 真机缺陷第十一次 ✓）
        //   以前直接贴 `lastOp` ✗ —— 而它是"最近一次**发起**的操作"：
        //   真机现场：ATTACH 发出后**同一毫秒**一条后台 SESSION_LIST 把它盖成了 "list" ✓
        //   ⇒ 服务端那句 `rejected a bad attach token` 被报成 `operation="list"` ✓
        //   ⇒ `SessionCenter` 的 `operation == OP_ATTACH` 不成立 ⇒ walk 不能立刻换下一条 ✓
        //   ⇒ 只能干等 2.5 秒超时（真机时间差 2.501 秒 ✓ 正是这么来的 ✓）。
        val op = attributeFailureOp()
        if (op != null) decrementInFlight(op)
        main.post { listener?.onSessionError(op ?: lastOp, message) }
    }

    // -----------------------------------------------------------------------
    // `KIND_SESSION_INFO` 的两种形状（陷阱②）
    // -----------------------------------------------------------------------

    private fun dispatchSessionInfo(count: Int, text: String) {
        val target = listener ?: return
        // 有事件回来了 ⇒ "正在等结果"的标记消掉 ✓（别让它飘到下一批无关的失败上 ✗）
        shell.sessionOpPending = false

        // 形状一：`SESSION_LIST` 应答 —— 第一行一定是 `boot=<执行端启动标识>` ✓
        val isListReply = text.lineSequence().firstOrNull()
            ?.startsWith(ShellEvent.BOOT_PREFIX) == true
        if (isListReply) {
            // 列表应答 ⇒ 这条后台操作拿到结果了 ✓（唯一能**无歧义**配对的一种 ✓）
            decrementInFlight(OP_LIST)
            // 空列表时 payload **只有** `boot=…` 那一行 ✓ ⇒ 这里就是"一台都没有" ✓
            // （`count` 是权威条数 ✓：> 0 就一定该解析出那么多行 ✓）
            val items = if (count <= 0) {
                emptyList()
            } else {
                ShellEvent.splitSessionLines(text).mapNotNull { parseSessionLine(it) }
            }
            target.onSessionList(items)
            return
        }

        // 形状二：单行。要么是单发的 `SESSION_INFO`（13 字段 ✓），
        // 要么是 `SESSION_OK`（3 字段 + 第三个字段是 0/1 ✓）
        val single = ShellEvent.splitSessionLines(text).firstOrNull() ?: return
        val fields = ShellEvent.parseSessionInfo(single)
        if (isSessionOk(fields)) {
            val id = fields[0].trim()
            // ★ 这条的 `code`（= 传进来的 `count`）**就是 attached 位** ✓
            //   （引擎：`with_code(if attached {1} else {0})` ✓）—— 第三个字段是它的
            //   文本副本 ✓。两者一致时用谁都行 ✓；万一不一致，**以 `code` 为准** ✓
            //   （位是引擎明确写进去的，文本只是渲染出来的 ✓）。
            val attached = if (count == 0 || count == 1) count == 1 else fields[2].trim() == "1"
            // ⚠️ 这里**不要**去找"随附的令牌" ✗（2026-10-06 协议侧确认 ✓）：
            //   `SESSION_OK` 的 payload 就是三字段的桩（`id / next_seq / 0` ✓）——
            //   令牌**永远不进事件批次** ✓ 不进 payload、不进日志、不进界面文案 ✓
            //   它只经两个**表级** JNI 进出客户端私有存储 ✓。
            //   某条会话自己的令牌这样拿：附着成功（执行端收到带令牌的 `SESSION_OK` 时
            //   已经按会话 id 记进它那张表了 ✓）⇒ `SessionCenter.syncTokenTable()`
            //   把整张表导出来合并进本地那份 ✓。
            target.onSessionInfo(SessionInfo(id = id, attached = attached))
            // `SESSION_OK` 是"附着 / 脱附 / 结束 / 清日志"这类命令的结果 ✓
            // ⇒ 按**同一个优先级**挑一条在飞的减掉 ✓（挑不到就什么都不减 ✓
            //   例如执行端主动单发的一条确认 ✓ 那时没有操作在等它 ✓）
            attributeFailureOp()?.let { decrementInFlight(it) }
            return
        }
        parseSessionLine(single)?.let {
            target.onSessionInfo(it)
            // 单发的完整 `SESSION_INFO`：可能是"新建 / 改名"的应答 ✓ 也可能是执行端主动报的 ✓
            // ⇒ 只在 `new` / `rename` 里挑一条在飞的减掉 ✓（挑不到就不减 ✓ 宁可少减不可错减 ✗：
            //   错减会让一条真正在等的操作失去身份 ⇒ 失败被贴到别的操作上 ✓ 那正是这次的 bug ✓）
            if ((inFlight[OP_NEW] ?: 0) > 0) decrementInFlight(OP_NEW)
            else if ((inFlight[OP_RENAME] ?: 0) > 0) decrementInFlight(OP_RENAME)
        }
    }

    /**
     * 一行会话描述（13 个字段，可能带第 14 个 `own`）→ [SessionInfo]。
     *
     * 短行（老执行端 / 被截断）**直接丢掉** ✗ 而不是给一堆默认值 ——
     * 那会造出一条"id 是空的、时间 1970"的假会话 ✓。
     */
    private fun parseSessionLine(line: String): SessionInfo? {
        val f = ShellEvent.parseSessionInfo(line)
        if (f.size < SESSION_FIELDS) return null
        val id = f[0].trim()
        if (id.isEmpty()) return null
        return SessionInfo(
            id = id,
            createdAtMs = secondsToMillis(f[1]),
            lastActivityMs = secondsToMillis(f[2]),
            elevate = f[3].trim().toIntOrNull() ?: SessionInfo.ELEVATE_NORMAL,
            cols = f[4].trim().toIntOrNull() ?: 0,
            rows = f[5].trim().toIntOrNull() ?: 0,
            attached = f[6].trim() == "1",
            logBytes = f[7].trim().toLongOrNull() ?: 0L,
            ringBytes = f[8].trim().toLongOrNull() ?: 0L,
            // f[9] total_seq / f[10] ring_start_seq / f[11] log_start_seq：
            // 客户端算 `from_seq` 用的是引擎自己那份 64 位账
            // （`ShellLink.receivedSeq` ✓ 不受 `seq_start` 只有低 32 位的影响 ✓），
            // 所以这里不进 [SessionInfo] ✓ —— 界面上要用再说 ✓
            logPath = f[12].trim(),
            // ★ 第 14 个字段 `own`（协议 v2 追加 ✓）：**有就读，没有当未知** ✓
            //   老执行端给的是 13 个字段 ⇒ 这里是 false ⇒ 调用方退回启发式，
            //   并且**用一次附身去验证** ✓ 不会把猜测当事实存下来 ✗
            //   （真机缺陷就是这么来的：猜错了却连令牌一起存了 ✓）
            ownSession = f.getOrNull(SESSION_OWN_FIELD)?.trim() == "1",
            // ★ 第 15 个字段 = **执行端给的会话名称**（协议 2026-10-06 扩字段 ✓）：
            //   有就读 ✓ 没有（老执行端只有 14 个字段）/ 是空串 ⇒ 空串 ✓
            //   两种都表示"执行端这边没有名字" ✓ 界面回退到本地表、再回退短 id ✓
            //   （见 `SessionCenter.nameOf` 的优先级 ✓）
            name = f.getOrNull(SESSION_NAME_FIELD)?.trim().orEmpty(),
        )
    }

    /**
     * ★ 陷阱①：**Unix 秒 → 毫秒** ✓。
     *
     * 不换算的话 `lastActivity` 显示成 1970-01-21 ✓（1.77e9 毫秒 ≈ 1970 年 1 月 ✓）。
     *
     * 那道 `MILLIS_ALREADY` 的防线是**防御性**的 ✓：1e11 秒 ≈ 公元 5138 年 ✓
     * 现实中不可能 ⇒ 比它大的值只可能是"执行端哪天真改成毫秒了" ✓
     * 那种时候再乘 1000 会算出公元 5 万年（`SimpleDateFormat` 直接给个怪年份 ✓）。
     */
    private fun secondsToMillis(raw: String): Long {
        val v = raw.trim().toLongOrNull() ?: return 0L
        if (v <= 0L) return 0L
        return if (v < MILLIS_ALREADY) v * 1000L else v
    }

    /**
     * `SESSION_OK` 的判别（陷阱②）。
     *
     * 三个条件同时成立才算：字段恰好 3 个 ✓ + 第一个字段是 32 位十六进制 id ✓ +
     * 第三个字段恰好是 `0`/`1` ✓（`attached` ✓）。
     */
    private fun isSessionOk(fields: List<String>): Boolean =
        fields.size == SESSION_OK_FIELDS &&
            isSessionId(fields[0].trim()) &&
            (fields[2].trim() == "0" || fields[2].trim() == "1")

    /** 会话 id 的形状：**32 位十六进制**（执行端自己生成的 ✓ 不是凭据 ✓）。 */
    private fun isSessionId(s: String): Boolean =
        s.length == SESSION_ID_LEN && s.all { c ->
            c in '0'..'9' || c in 'a'..'f' || c in 'A'..'F'
        }

    /** 操作名 → **在飞条数**（见 [send] 与 [attributeFailureOp] ✓）。 */
    private val inFlight = mutableMapOf<String, Int>()

    companion object {
        /**
         * 会话保活（`SESSION_*`）需要的执行端协议版本。
         *
         * = `bshell_proto::KEEPALIVE_PROTOCOL_VERSION` ✓（`crates/bshell-proto/src/message.rs`
         * 里它等于 `PROTOCOL_VERSION` = 2 ✓）。协议侧哪天再抬这个数 ✓ 这里跟着改 ✓
         * —— `TerminalSession` 里还有一份同样的常量（它判"要不要拆连接" ✓），**两处都要改** ✓。
         */
        const val SESSION_PROTOCOL_VERSION = 2

        /** 操作名（`SessionApi.Listener.onSessionError` 的 `operation` 参数 ✓）。 */
        const val OP_LIST = "list"
        const val OP_ATTACH = "attach"
        const val OP_DETACH = "detach"
        const val OP_KILL = "kill"
        const val OP_CLEAR = "clearLog"

        /** 新建会话的操作名 ✓（[SessionCenter] 按它给"新建失败"那句人话 ✓）。 */
        const val OP_NEW = "newSession"

        /** 改名的操作名 ✓（[SessionCenter] 按它给"改名失败"那句人话 ✓）。 */
        const val OP_RENAME = "rename"

        /**
         * 失败归属的优先级 ✓（用户 2026-10-06 定的 ✓）。
         *
         * 挑**第一个在飞的** ⇒ 错误最可能属于"用户 / 流程正在等结果"的那条 ✓；
         * `list` 排在最后：它是后台动作 ✓ 绝不该抢走 `attach` 的身份 ✗
         * （真机缺陷第十一次就是这么发生的 ✓）。
         * 一个都不在飞 ⇒ 才退回 [lastOp] ✓（极少数主动失败，例如协议侧直接报错 ✓）。
         */
        private val FAILURE_OP_PRIORITY = listOf(
            OP_ATTACH,
            OP_NEW,
            OP_KILL,
            OP_CLEAR,
            OP_DETACH,
            OP_RENAME,
            OP_LIST,
        )

        /** `encode_session_info` 的字段个数（固定 13 ✓）。 */
        private const val SESSION_FIELDS = 13

        /** `SESSION_OK` 的字段个数（`id \t next_seq \t attached` ✓）。 */
        private const val SESSION_OK_FIELDS = 3

        /** `own` 字段的下标（协议 v2 追加的第 14 个字段 ✓ 0 / 1 ✓）。 */
        private const val SESSION_OWN_FIELD = 13

        /**
         * **名称**字段的下标（协议 2026-10-06 追加的**第 15 个**字段 ✓ 0-based = 14 ✓）。
         *
         * 空串 = 执行端这边没有名字 ✓ 老执行端只有 14 个字段 ⇒ 取不到 ⇒ 空串 ✓
         * （Kotlin 的 `split` **保留**末尾空字段 ✓ 所以"15 个字段但名字为空"也会解析出空串 ✓。
         * 万一哪版执行端把空字段裁掉了，这里同样得到空串 ⇒ 行为一致 ✓）。
         */
        private const val SESSION_NAME_FIELD = 14

        /** 会话 id 的长度（32 位十六进制 ✓）。 */
        private const val SESSION_ID_LEN = 32

        /** 比它小就当成"秒"（见 [secondsToMillis] 的注释 ✓）。 */
        private const val MILLIS_ALREADY = 100_000_000_000L

        private const val OP_SESSION = "session"
    }

    init {
        // 和 `onBtList` / `onBtCopy` 同一个套路 ✗：`ShellLink` **只有一个** listener
        // （就是 `TerminalSession` ✓），会话事件只能由它转出来 ✓。
        // ⚠️ 这几个都是**单槽** ✓ —— 今天只有本类用 ✓（谁要再用就得改成回调列表 ✓）
        shell.onSessionInfoEvent = { count, text -> onSessionInfo(count, text) }
        shell.onSessionReplayEvent = { id, seqStart, bytes -> onSessionReplay(id, seqStart, bytes) }
        shell.onSessionGoneEvent = { id -> onSessionGone(id) }
        shell.onSessionErrorEvent = { message -> onSessionFailure(message) }
        // ★ 协议级错误也接进来 ✓（2026-10-06 真机缺陷第十二次 ✓）：
        //   执行端拒绝一次附着回的就是协议级 `Message::Error` ✓ 它不走上面那条 `Failure`
        //   事件通路 ✗ ⇒ 把归属判断交回本类 ✓（只有在真有会话操作在飞时才认领 ✓）
        shell.onProtocolErrorClaim = { stage, message -> claimProtocolError(stage, message) }
    }
}
