package com.bshell.sender.miuix.session

/**
 * 一条**执行端**的会话（协议里的 `SESSION_INFO`）。
 *
 * 字段与协议一一对应，单位写清楚：
 * * [createdAtMs] / [lastActivityMs] —— **Unix 毫秒**（执行端报什么就用什么；
 *   报秒的话界面会显示成 1970 年，所以协议侧必须统一成毫秒 ✓）
 * * [elevate] —— 0 普通 / 1 root / 2 Shizuku（与 [TerminalSession.MODE_EXEC] 那套身份取值一致）
 * * [cols] / [rows] —— PTY 尺寸
 * * [attached] —— **当前有没有客户端正附着**（不是"我附着着"✗；那是 [SessionCenter.currentId]）
 * * [logBytes] / [ringBytes] —— 占用：磁盘上的日志大小 / 内存环形缓冲大小
 * * [logPath] —— 日志在执行端的位置。**留空就用 [DEFAULT_LOG_PATTERN]** ✓
 *   （相对路径由执行端的文件通道按接收目录解析 ✓ —— 见 `crates/bshell-core/src/file.rs`
 *   的 `resolve()` ✓）
 * * [ownSession] —— 协议 v2 追加的**第 14 个字段** ✓（取值 0 / 1 ✓）：这一条就是
 *   「**本连接的自动会话**」✓。它是唯一硬的判据 ✗ —— 没有它就只能靠启发式猜"哪条是自己的" ✓
 *   而真机上真的猜错过（2026-10-06：把一条旧会话当成自己的存了下来 ✓
 *   下次附回被 `rejected a bad attach token` ✗）。执行端没给这个字段时一律 false ✓
 *   （= 未知 ✓ 这时退回启发式，并且**用一次附身去验证** ✓ 见 `SessionCenter` 的认领流程 ✓）。
 */
data class SessionInfo(
    val id: String,
    val createdAtMs: Long = 0L,
    val lastActivityMs: Long = 0L,
    val elevate: Int = ELEVATE_NORMAL,
    val cols: Int = 0,
    val rows: Int = 0,
    val attached: Boolean = false,
    val logBytes: Long = 0L,
    val ringBytes: Long = 0L,
    val logPath: String = "",
    val ownSession: Boolean = false,
    /**
     * **执行端给的会话名称**（`SESSION_INFO` 的第 15 个字段 ✓ 2026-10-06 协议扩字段 ✓）。
     *
     * 空串有两种来源，**都表示"执行端这边没有名字"** ✓：
     *   * 老执行端只有 14 个字段 ⇒ 解析出来恒为空 ✓
     *   * 新执行端明确说这条会话没有名字 ✓
     * 界面据此回退：**执行端名称 > 本地表 > 创建时间** ✓（见 `SessionCenter.titleOf` ✓）。
     * 名字跟着会话走 ✓ 所以另一台设备连上来也能看到同一个名字 ✓ —— 这正是这次改造的目的 ✓。
     */
    val name: String = "",
) {
    // ⚠️ 这里**故意没有**任何"令牌"字段 ✗（2026-10-06 协议侧确认 ✓）：
    //   附身令牌**永远不进事件批次** —— 不进 `SESSION_INFO` / `SESSION_OK` 的 payload、
    //   不进日志、不进界面文案 ✓ 它只经那两个**表级** JNI 进出客户端的私有存储 ✓
    //   （见 [SessionApi.importTokenTable] / [SessionApi.exportTokenTable] ✓）。
    //   拿到某条会话自己的令牌的正确姿势：附着成功（执行端那时按会话 id 记进了它的表 ✓）
    //   ⇒ `SessionCenter.syncTokenTable()` 把整张表导出来合并进本地那份 ✓ ——
    //   **不要再想着给这个 data class 加令牌字段** ✗，那条路是被明确否掉的 ✓。
    /** 诊断用短 id（前 8 位；短于 8 位就原样 ✓）。 */
    val shortId: String get() = if (id.length <= SHORT_ID_LEN) id else id.take(SHORT_ID_LEN)

    companion object {
        const val ELEVATE_NORMAL = 0
        const val ELEVATE_ROOT = 1
        const val ELEVATE_SHIZUKU = 2

        private const val SHORT_ID_LEN = 8

        /**
         * 日志路径的**兜底**模板 ✓（`%s` = 会话 id）。
         *
         * 相对路径 ⇒ 执行端会解析到它的**接收目录**下 ✓（默认
         * `/sdcard/Download/BluetoothShell` ✓）⇒ 实际是
         * `/sdcard/Download/BluetoothShell/sessions/<id>.log` ✓
         *
         * ⚠️ 这只是**客户端这边的兜底** ✗ —— 协议侧一旦在 `SESSION_INFO` 里给了
         * `log_path`，一律以它为准 ✓（执行端换目录时客户端不用改 ✓）
         */
        const val DEFAULT_LOG_PATTERN = "sessions/%s.log"
    }
}

/**
 * 会话/历史功能通往 **Rust 协议引擎**的那道门（本文件就是那道门的形状 ✓）。
 *
 * ## 为什么是一个 `interface` ✗
 *
 * 这 6 条消息（`SESSION_LIST` / `SESSION_INFO` / `SESSION_ATTACH` / `SESSION_DETACH` /
 * `SESSION_KILL` / `SESSION_REPLAY`）的**收发实现**在 Rust 侧的
 * `crates/bshell-android/src/{jni.rs,engine.rs}` ✗ —— 那两个 crate **不在**
 * 这个客户端的边界内 ✓ 所以界面这一侧只对着本接口编程 ✓：
 *
 * * 今天：注入 [UnavailableSessionApi] ✓ → 覆盖层照常打得开 ✓ 只是如实告诉用户
 *   "协议侧还没接上" ✓ **不会崩、不会假装成功** ✓
 * * Rust 侧就位之后：写一个 `ShellLinkSessionApi(link: ShellLink)`（约 60 行 ✓
 *   每个方法就是「调一个 native 方法 + 把回调转给 [Listener]」✓）在这里注入即可 ✓
 *   —— 界面与 [SessionCenter] 一行都不用改 ✓
 *
 * ## 需要 Rust 侧提供的东西（签名级，见本次汇报的第 3 节）
 *
 * ```
 * // crates/bshell-android/src/jni.rs + BshNative.kt（Kotlin 声明）
 * external fun nativeSessionList(handle: Long): Int                                  // 排一条 SESSION_LIST
 * external fun nativeSessionAttach(handle: Long, id: String, fromSeq: Long): Int      // SESSION_ATTACH
 * external fun nativeSessionDetach(handle: Long, id: String): Int                     // SESSION_DETACH
 * external fun nativeSessionKill(handle: Long, id: String): Int                       // SESSION_KILL
 * // 事件侧（EventCodec 的 kind 值必须与 engine.rs 的 EventKind 对齐 ✓）：
 * //   KIND_SESSION_INFO   = 13   payload = SESSION_INFO 的字段串（见下）
 * //   KIND_SESSION_REPLAY = 14   payload = 原始字节；code = ？ 由协议侧定
 * //   KIND_SESSION_GONE   = 15   payload = id（会话被结束/自然退出）
 * ```
 *
 * ⚠️ `SESSION_REPLAY` 的 `seq_start` **必须能带到 Kotlin 侧** ✗ ——
 * `EventCodec` 的线格式里只有 `id/code/flags/payload` 四个位置 ✓
 * 建议：`code` 放 seq 的低 32 位 ✓（或者 payload 前面拼 8 字节大端 seq ✓ 两者都行，
 * 只要 [SessionApi.Listener.onSessionReplay] 拿得到 ✓）。
 *
 * ⚠️ `SESSION_INFO` 的字段串建议用**制表符分隔**（和现有 `NET_INFO` / 文件事件一个风格 ✓）：
 * ```
 * id \t created_at_ms \t last_activity_ms \t elevate \t cols \t rows \t attached \t log_bytes \t ring_bytes \t log_path
 * ```
 * `attached` 用 `0` / `1` ✓（和现有布尔字段的写法一致 ✓）
 */
interface SessionApi {

    /**
     * 协议侧推上来的回调。
     *
     * ⚠️ 和 `ShellLink.Listener` 一样：**回调来自读循环线程** ✗ ——
     * 实现方（Rust 桥接那层）应当自己切回主线程再调 ✗，或者由
     * [SessionCenter] 兜底（它已经按主线程处理 ✓ 见 `onSessionList` 的注释 ✓）。
     * 本项目现有的规矩是**桥接层不切线程、上层切** ✓（见 `TerminalSession.onFileList` ✓）。
     */
    interface Listener {
        /** 一份完整的在线会话列表（`SESSION_LIST` 的应答 ✓）。 */
        fun onSessionList(items: List<SessionInfo>)

        /** 单条会话的状态变化（附着 / 断开 / 最后活动更新 ✓）。 */
        fun onSessionInfo(info: SessionInfo)

        /** 附着成功后的回放块（`SESSION_REPLAY` ✓）。`seqStart` = 这一块的起始序号。 */
        fun onSessionReplay(id: String, seqStart: Long, bytes: ByteArray)

        /** 会话被结束或自然退出（`SESSION_GONE`）。 */
        fun onSessionDetached(id: String)

        /** 某次操作被拒 / 协议报错。`operation` 是 `list` / `attach` / `kill` / … */
        fun onSessionError(operation: String, message: String)
    }

    /** 协议侧到底接上了没有。false 时界面会明说"还没接上"，而不是装作空列表。 */
    val available: Boolean

    fun setListener(listener: Listener?)

    /** 请求会话列表。返回 false = **没排进发送队列**（引擎不可用 / 未握手）。 */
    fun listSessions(): Boolean

    /** 附着到 `id`，从序号 [fromSeq] 开始回放（0 = 从执行端能给的起点）。 */
    fun attach(id: String, fromSeq: Long): Boolean

    /** 断开附着（**不结束**那个会话 ✓）。 */
    fun detach(id: String): Boolean

    /** 结束（杀掉）一个会话。 */
    fun kill(id: String): Boolean

    /**
     * 把"在飞的操作"全部清零 ✓（2026-10-06 真机缺陷第十一次 ✓）。
     *
     * 什么时候调：**链路断开**与**每次握手**时 ✓ —— 那条链路上不会再有结果回来了 ✗
     * 留着旧计数，后面一次失败就可能被贴到一条早就结束的操作上 ✓
     * （例如上一代的 `attach` 还"在飞" ⇒ 这一次的 `clearLog` 失败被说成"附着失败" ✗）。
     *
     * 为什么放在接口上 ✗：计数住在协议桥（`ShellLinkSessionApi`）里 ✓
     * 而"断线了 / 换了一代连接"这件事只有上层（`SessionCenter`）知道 ✓。
     */
    fun resetInFlight()

    /**
     * 请求执行端**新建**一条会话（2026-10-06 用户要的「新建会话」✓）。
     *
     * 语义与别的方法一致：**只负责把请求排进发送队列** ✓ 成败之后另有事件 ✓：
     *   * 成功 ⇒ 执行端回一条该会话的 `SESSION_INFO`（沿用现有的 [Listener.onSessionInfo] ✓
     *     **不新造事件类型** ✗）⇒ 调用方（`SessionCenter`）据此拿到新会话 id 并自动附着 ✓
     *   * 失败 ⇒ `Failure` 事件 ⇒ 界面给一句人话 ✓（**不断开连接** ✗）
     *
     * @param cols / rows 新会话的 PTY 尺寸
     * @param elevate 执行身份：0 普通 / 1 root / 2 Shizuku（与 [SessionInfo.ELEVATE_*] 一致 ✓）
     * @param open ★ 2026-10-07（用户要求：凭据可选、创建时选）★
     *   `true` ⇒ 这条会话**不要凭据** ✓ 任何设备都能附上去 ✓
     *   （为的是「多设备共用同一条会话」✓ 用户原话：「多会话不应该需要凭据才能
     *   连接，否则无法在多设备使用同一个会话」✓）。
     *   `false`（默认）⇒ 与以前**完全一样**：只有拿着这条会话令牌的那条连接能操作它 ✓。
     *   ⚠️ 执行端到底照办没有，由它回的 `SESSION_OK.open` 决定 ✓
     *   老执行端不认识这个字段 ⇒ 一律要凭据 ✓（客户端会照旧保存令牌 ✓ 不会
     *   出现"客户端以为不用带、执行端却要"的死结 ✓）。
     */
    fun createSession(cols: Int, rows: Int, elevate: Int, open: Boolean): CreateResult

    /**
     * 给会话改名（`SESSION_RENAME` ✓ 2026-10-06 协议新增 ✓）—— **名字跟着会话走** ✓。
     *
     * 为什么要走协议 ✗：只写本地的话，两台设备/两条连接看到的名字不一样 ✓
     * 而用户要的正是"换设备也能看到" ✓。名称**空串 = 清除** ✓。
     *
     * 应答是一条 `SESSION_INFO`（那条会话 ✓）⇒ 由 [Listener.onSessionInfo] 送上来 ✓
     * ⇒ 列表以那条应答为准刷新 ✓（不需要另造事件类型 ✓）。
     * 失败：`Unauthorized`（令牌不对）/ `NotFound`（会话不在了）/ 老执行端不认识这条消息 ✓。
     *
     * @return 见 [RenameResult] ✓
     */
    fun renameSession(id: String, name: String): RenameResult

    /** [renameSession] 的发起结果 —— 界面要据此说**不同**的话 ✓。 */
    enum class RenameResult {
        /** 请求排进队列了 ✓（结果等那条 `SESSION_INFO` 应答 ✓）。 */
        QUEUED,

        /**
         * 这台执行端**不认识**这条消息（老版本 ✓）或者协议侧没接上 ✓ ⇒
         * 界面**退回本地改名** ✓ 但必须如实说明"名字只存在本机" ✗
         * —— 绝不能让用户以为对方也看得到 ✓。
         */
        NOT_SUPPORTED,

        /** 请求没排进队列（没握手 / 引擎报错 ✓）。 */
        FAILED,
    }

    /**
     * 把**本地存的整张会话令牌表**导入引擎（2026-10-06 用户追加的要求 ✓）。
     *
     * 为什么需要 ✗：协议两侧已经定了"每条新建的会话有它自己的附身令牌" ✓，
     * 而引擎里那张"会话 id → 令牌"的表**只在内存里，连接一断就没了** ✗ ⇒
     * 用户新建一条会话、跑点东西、杀掉 App 再回来 ⇒ 那条会话就附不回去了 ✓
     * （自动会话不受影响：它用握手令牌，客户端本来就落了盘 ✓）。
     *
     * 语义：**合并** ✓ 同一个 id 覆盖 ✓ 不会冲掉本次连接自动会话的令牌 ✓。
     * 表格式与 prefs 里的 `session_tokens` **完全一致** ✓：
     * 每行一条，`id:令牌hex` ✓ 行间换行 ✓（`TerminalSession.exportSessionTokens()` ✓）。
     *
     * **时序是硬要求** ✗：必须在**握手之后、第一次 `session_attach` 之前**导入 ✓ ——
     * 表的键是执行端下发的会话 id，晚于 attach 就白导了 ✓
     * （现在的接入点是 `SessionCenter.onHandshake` ✓ 正好在那里 ✓）。
     *
     * @return 引擎收下了没有（`>= 0` ⇒ 收下，可能是 0 条 ✓；`-1` ⇒ 句柄无效 ⇒ 只打日志、不做别的 ✓）
     */
    fun importTokenTable(table: String): Boolean

    /**
     * 把引擎那张表**导出来** ✓（合并进本地表之后再落盘 ⇒ 两边不会越走越偏 ✓）。
     *
     * 引擎入口还没落地时返回空串 ✓；调用方（`SessionCenter.syncTokenTable`）对空串**什么都不做** ✓
     * —— 绝不能拿空串去覆盖本地那份 ✓（那就是把新会话的令牌全丢了 ✗）。
     */
    fun exportTokenTable(): String

    /** [createSession] 的发起结果 —— 界面要据此说**不同**的话 ✓。 */
    enum class CreateResult {
        /** 请求排进队列了 ✓（结果等 `SESSION_INFO` / `Failure` ✓）。 */
        QUEUED,

        /**
         * 客户端这一侧**还没接上引擎入口** ✗ ——
         * 也就是 `BshNative.nativeSessionNew` 与 `ShellLink.sessionNew` 还没在共享源码里落地 ✓
         * （那两个文件都不在 -m 客户端的边界内 ✗ 见 `ShellLinkSessionApi.createSession` ✓）。
         * 界面要说"这个功能还没接上"，而不是"新建失败" ✗ —— 后者会让人以为执行端拒绝了 ✓。
         */
        NOT_WIRED,

        /** 请求没排进队列（没握手 / 协议版本不够 / 引擎报错 ✓）。 */
        FAILED,
    }

    /**
     * 清理某个会话的日志。
     *
     * 返回 **false = 协议侧不支持这个操作** ✓ —— 调用方（[SessionCenter]）会退回
     * **现成的文件通道**去截断 ✓（上传一个 0 字节文件到日志路径 = 执行端
     * `begin_write(offset = 0)` 的 `truncate(true)` ✓ 见 `crates/bshell-core/src/file.rs`）。
     */
    fun clearLog(id: String): Boolean
}

/**
 * 协议侧还没接上时的占位实现 ✓。
 *
 * 它的存在是**刻意的** ✗：与其让界面拿一个空列表（用户会以为"执行端真的没有会话"✗），
 * 不如如实说"这一块要等协议侧" ✓ —— [available] 为 false，覆盖层据此显示一句说明 ✓。
 */
object UnavailableSessionApi : SessionApi {
    override val available: Boolean = false

    override fun setListener(listener: SessionApi.Listener?) = Unit

    override fun listSessions(): Boolean = false

    override fun attach(id: String, fromSeq: Long): Boolean = false

    override fun detach(id: String): Boolean = false

    override fun kill(id: String): Boolean = false

    /** 占位实现没有在飞计数 ✓ 空操作 ✓。 */
    override fun resetInFlight() = Unit

    override fun createSession(
        cols: Int,
        rows: Int,
        elevate: Int,
        open: Boolean,
    ): SessionApi.CreateResult = SessionApi.CreateResult.NOT_WIRED

    override fun renameSession(id: String, name: String): SessionApi.RenameResult =
        SessionApi.RenameResult.NOT_SUPPORTED

    override fun importTokenTable(table: String): Boolean = false

    override fun exportTokenTable(): String = ""

    override fun clearLog(id: String): Boolean = false
}
