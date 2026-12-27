package com.bshell.sender

/**
 * 完整的 JNI 接口层。
 *
 * 每个函数一一对应 `crates/bshell-android/src/jni.rs` 里导出的
 * `Java_com_bshell_sender_BshNative_*` 符号。接口只传整数和字节数组，
 * 所以 Rust 那边不需要任何回调机制。
 *
 * handle 是 Rust 那边持有的裸指针，[nativeNew] 必须与 [nativeFree] 配对。
 *
 * 注意：JNI 符号名由「类名 + 方法名」决定，所以这个类**不能改名、不能换包名**，
 * 否则 Rust 导出的符号就对不上了。改完可以用
 * `scripts\test-jni-host.ps1` 在桌面 JVM 上验证一遍。
 */
internal object BshNative {
    init {
        System.loadLibrary("bshell_android")
    }

    /** Rust 核心实现的协议版本。 */
    external fun nativeProtocolVersion(): Int

    // -----------------------------------------------------------------------
    // WiFi 并行文件传输
    //
    // 这一块**不经过蓝牙那条会话**：Rust 直接开 TCP，N 条连接 = N 个线程。
    // 所以它只看 WiFi 地址和端口，跟当前蓝牙连没连没关系。
    // -----------------------------------------------------------------------

    /**
     * 发起一次传输。返回 0 = 已开始，-1 = 上一个还没结束或起线程失败。
     *
     * @param upload true 把 [localPath] 传到对端叫 [remotePath]；
     *               false 把对端的 [remotePath] 取回存到 [localPath]。
     * @param threads 1~64，超过会被夹住。
     */
    external fun nativeTransferStart(
        host: String,
        port: Int,
        token: String,
        localPath: String,
        remotePath: String,
        threads: Int,
        upload: Boolean,
    ): Int

    /** 读进度：`已传\t总数\t是否在跑\t错误`。 */
    external fun nativeTransferProgress(): String

    /**
     * 取消正在跑的 WiFi 传输。返回 1 = 确实有一个在跑、标记已打上。
     *
     * 只打标记不掐连接：几十个连接可能正各自读着一块数据，硬掐会留下半截
     * 文件。worker 会在下一个块边界自己收手。
     */
    external fun nativeTransferCancel(): Int

    // -----------------------------------------------------------------------
    // 蓝牙文件上传
    //
    // 蓝牙只有一条链路，而且是 Kotlin 持有的 socket，所以不能像 WiFi 那样
    // 自己开连接、也不该一口气把文件全塞进发送队列（会吃爆内存）。
    // 用「泵」：Rust 读文件 + 组帧，Kotlin 循环驱动并把字节抽走写进 socket。
    // -----------------------------------------------------------------------

    /** 开始上传。返回文件大小，失败返回 -1。 */
    external fun nativeFileBeginUpload(handle: Long, localPath: String, remotePath: String): Long

    /** 推一块（队列满时会直接返回 1 让你先歇会儿）。1 = 继续，0 = 推完，-1 = 出错。 */
    external fun nativeFilePump(handle: Long): Int

    /** 上传进度：`已发\t总数\t是否结束`。 */
    external fun nativeFileProgress(): String

    /** 清掉上传状态。 */
    external fun nativeFileReset()

    /** 上次文件操作失败的原因。 */
    external fun nativeFileLastError(): String

    /** 发送队列里还压着多少字节（上传循环做背压、判断是否真的发完）。 */
    external fun nativeOutLen(handle: Long): Int

    /**
     * 蓝牙上列对端一个目录。结果**异步**回来，是个 `FILE_LIST_OK` 事件
     * （蓝牙这条路上所有往返都是异步的）。
     */
    external fun nativeFileList(handle: Long, path: String): Int

    /** 蓝牙上下载一个文件。数据以 `FILE_DATA` 事件回来，结束是 `FILE_END`。 */
    external fun nativeFileGet(handle: Long, path: String, offset: Long, length: Long): Int

    /** 让对端**就地**复制/移动。结果是个 `FILE_OK` 事件。 */
    external fun nativeFileCopy(
        handle: Long,
        from: String,
        to: String,
        moveIt: Boolean,
    ): Int

    /**
     * WiFi 上让对端就地复制/移动。**阻塞**，放后台线程。
     * 返回最终落点路径；出错时以 `!` 开头。
     */
    external fun nativeWifiCopy(
        host: String,
        port: Int,
        token: String,
        from: String,
        to: String,
        moveIt: Boolean,
    ): String

    /**
     * WiFi 上列对端一个目录。**阻塞调用**，要放到后台线程里。
     *
     * 返回文本的格式和蓝牙那条 `FILE_LIST_OK` 事件完全一致，
     * 界面只要一套渲染代码。出错时以 `!` 开头。
     */
    external fun nativeWifiList(host: String, port: Int, token: String, path: String): String

    external fun nativeNew(): Long
    external fun nativeFree(handle: Long)

    /** `mode`：0 = exec，1 = shell。把握手包放进发送队列。 */
    /**
     * 握手。
     *
     * `elevate` 是**客户端点名的执行身份**：0 普通 / 1 root / 2 Shizuku。
     * 服务端只负责有没有这个能力，用哪个由这里决定。
     */
    external fun nativeHello(handle: Long, token: String, mode: Int, elevate: Int, cols: Int, rows: Int): Int

    /** 会话中途切换执行身份（0 普通 / 1 root / 2 Shizuku）。 */
    external fun nativeSetElevate(handle: Long, elevate: Int): Int

    /** 排入一条命令，返回后续输出会带的关联 id。 */
    external fun nativeExec(handle: Long, cmd: String, timeoutMs: Int): Int

    external fun nativeCancel(handle: Long, id: Int)
    external fun nativePing(handle: Long): Int
    external fun nativeBye(handle: Long, reason: String)

    /**
     * 把原始字节写进远端命令的 stdin。
     *
     * 终端模式下每个按键都走这里，不做行缓冲——`vim`、`top` 要的就是
     * 「按一下立刻到」。
     */
    external fun nativeStdin(handle: Long, id: Int, data: ByteArray): Int

    /** 上报终端窗口大小；服务端会转成 `TIOCSWINSZ`。 */
    external fun nativeResize(handle: Long, id: Int, cols: Int, rows: Int): Int

    // -----------------------------------------------------------------------
    // 会话保活 / 重连续接（协议 v2，见 crates/bshell-proto 的 SESSION_* 那一组）
    //
    // 这四个和下面三个事件是配套的：**只排队、异步回**。
    // 返回值 0 = 已排进发送队列（**不代表对端收到了**）；
    //        -1 = 一条都没排进去（句柄无效，或**没握手成功 / 这台执行端
    //             不支持保活**）。
    //
    // 为什么「没握手就不发」是硬规则：v1 执行端的解码器是白名单，收到未知
    // kind 会直接断开——用户看到的是「一连上就掉线」。
    //
    // ⚠️ 调完拿到 0 之后**必须自己触发一次 [ShellLink.flushPending]**：
    // 引擎只负责排队，真正写 socket 的是写入线程，而读循环这时正阻塞在
    // read() 上，指望不上。
    //
    // ⚠️ **附身令牌不经过这几个方法**：`HELLO_OK` 里拿到的那个留在 Rust 引擎
    // 内部，只有下面那两个 export / import 是它的出入口
    // （拿到令牌的人可以接管这个会话，包括 root 会话）。
    // -----------------------------------------------------------------------

    /**
     * 枚举执行端**还活着**的会话。结果是一条 `KIND_SESSION_INFO` 事件
     * （`payload` 里每个会话一行，制表符分隔）。
     */
    external fun nativeSessionList(handle: Long): Int

    /**
     * 附回一个会话，并从 [fromSeq] 起补齐断线期间的输出。
     *
     * [fromSeq] 是「已经显示到哪」的**下一个字节序号**（第一次附传 0），
     * 不是「要跳过多少字节」。执行端先回一条 `SESSION_OK`（带对齐后的
     * `next_seq`），再回若干 `SESSION_REPLAY`，然后转入实时转发。
     */
    external fun nativeSessionAttach(handle: Long, id: String, fromSeq: Long): Int

    /** 从会话上**脱附**（会话继续跑：解释器、前台作业、输出落盘都不受影响）。 */
    external fun nativeSessionDetach(handle: Long, id: String): Int

    /** **真的**结束一个会话（解释器体面退出，不行再杀进程树）；日志保留。 */
    external fun nativeSessionKill(handle: Long, id: String): Int

    /**
     * 清掉一个会话的**磁盘日志**（内存 ring 不动，会话也不受影响）。
     *
     * 执行端把日志截断为 0，并把「日志里第一个字节的序号」抬到当前总序号。
     * 不走这条就得靠「上传一个 0 字节文件到日志路径」凑合，那是文件传输
     * 接口，语义完全不对。
     */
    external fun nativeSessionClearLog(handle: Long, id: String): Int

    /**
     * **主动新建**一条会话（`SESSION_NEW`，kind `0x78`）。
     *
     * [cols] / [rows] 是新会话的窗口尺寸，传 0 表示用执行端自己的配置；
     * [elevate] 是执行身份（普通 0 / root 1 / shizuku 2），拿不到该身份时
     * 执行端会回 `Denied`，一条会话都不会建。
     *
     * 与上面那几个一样：**只排队、异步回**。回信是两条，按顺序：
     * 先 `SESSION_OK`（`attached = false`，并带上**这条新会话自己的**附身
     * 令牌），再 `SESSION_INFO`（新会话的元数据，其中 `own = 0`——`own` 的
     * 语义是「发起本次请求那条连接的自动会话」，新建出来的不是）。
     *
     * ⚠️ 新会话有**它自己**的令牌，不是本次连接握手那个。客户端要用回信里
     * 那份去附身，并把「会话 id 到令牌」记进本地表，否则客户端一断线这份
     * 令牌就没了，下次重连会附不回来（自动会话不受影响，它用的是握手令牌）。
     *
     * ★ 2026-10-07（用户要求：凭据可选、创建时选）★ [open]：
     * 非 0 ⇒ 请求执行端把这条会话建成**不要凭据**的 ✓ 任何设备都能附 ✓
     * （为的是「多设备共用同一条会话」—— 令牌只在创建它的那条连接里给过一次，
     *  别的设备拿不到 ⇒ 那种会话对它就永远打不开）。
     * 传 0（默认）⇒ 与以前**完全一样**：只有拿着这条会话令牌的连接能操作它。
     * 执行端到底照办没有，由它回的 `SESSION_OK.open` 决定；老执行端不认识
     * 这个字段 ⇒ 一律要凭据 ⇒ 客户端照旧保存令牌（不会出现"客户端以为不用带、
     * 执行端却要"的死结）。
     *
     * 新建出来的会话是**未附着**状态：发起请求的连接仍附着在原来那条上，
     * 想切过去要再发一次 [nativeSessionAttach]。
     */
    external fun nativeSessionNew(
        handle: Long,
        cols: Int,
        rows: Int,
        elevate: Int,
        open: Int,
    ): Int

    /**
     * 给一条会话**改名**（`SESSION_RENAME`，kind `0x79`）。
     *
     * [name] 是执行端与所有客户端**共享**的那份名称（不再是本机别名）：
     * 改完之后，别的设备连上来看到的也是这个名字。
     * **传空串 = 清除名称**，那条会话回到只显示短 id。
     *
     * 与上面那几个一样：**只排队、异步回**。回信是一条 `SESSION_INFO`，
     * 内容是改名之后的那条会话（含新名称），界面据此刷新即可。
     *
     * 失败：`Unauthorized`（这条会话自己的令牌与引擎里那份对不上）、
     * `NotFound`（会话不在了）；老执行端**不认识**这条消息（它的解码白名单
     * 会报错），这时调用方应当退回「只在本机显示」并**如实告诉用户名字没有
     * 共享出去**。
     *
     * 名称里**不能有 TAB**：协议那条字段行是按 TAB 分隔的，名称带 TAB 会把
     * 字段行拆坏（换行同理）。清洗是调用方与执行端两侧共同的责任。
     */
    external fun nativeSessionRename(handle: Long, id: String, name: String): Int

    /**
     * **上一次按会话操作**用的是哪个令牌 —— 只给排查用的一行摘要。
     *
     * 返回形如 `sessionRename id=2ad2aec6 token_sha=3f1a9c2b from=handshake`
     * 的一行文本（**已经拼好**，调用方直接接在日志后面即可）：
     *
     * * `token_sha` 是令牌的 **SHA-256 前 8 个十六进制字符**（**不可反推**）；
     * * `from` 是来源：`session-table`（命中「会话 id → 它自己的令牌」那张表）、
     *   `handshake`（回落本次连接的握手令牌）、`none`（两边都没有 ⇒ **它不是**回落成功）；
     * * `id` 是**短 id**（前 8 位）。
     *
     * ⚠️ **纪律**：摘要里**没有**令牌本身，也没有它的任何可逆编码 ——
     * 引擎侧有一条断言专门要求这行文本里不得出现令牌的 hex。**别往这里加字段**，
     * 除非你能保证加进去的东西同样不可反推。
     *
     * 还没做过任何按会话操作时返回**空串**（不会打出半截行）。
     */
    external fun nativeLastTokenUse(handle: Long): String

    /**
     * 会话类请求的确认（`SESSION_OK`）。**这个符号不在最初约定的四个里**，
     * 是接客户端 `SessionApi.clearLog` 时补的第五个——不补的话界面只能退回
     * 「上传 0 字节文件截断日志」那条歪路。
     *
     * ## 附身令牌的导出 / 导入
     *
     * 下面两个是令牌**唯一**的出入口，存在的理由是用户那句原话：
     * 「客户端 App 被杀掉，过一会儿回来还能接回原来那个会话」。
     *
     * 令牌只在**握手那一次**下来，而客户端进程一死，引擎（连同内存里那份
     * 令牌）一起没了，执行端那边的会话却还活着——不落盘就**附不回去**
     * （服务端回 `Unauthorized`），用户看到的就是「我的会话丢了」。
     *
     * ⚠️ **纪律**：令牌不打印到日志、不进事件回调、不显示在界面上，
     * 只在这两个方法里出现。调用方落盘时也别顺手打个 log。
     */

    /**
     * 导出当前附身令牌的 **hex** 形式，交给 Kotlin 落盘
     * （SharedPreferences 的 `saveAttachToken`）。
     *
     * **空串 = 还没有令牌**（没握手，或这台执行端不支持保活）。
     * 这是一个正常状态，**不抛异常** —— 调用方据此决定「不存」就行。
     */
    external fun nativeSessionExportToken(handle: Long): String

    /**
     * 把落盘过的令牌写回引擎（下次 `ATTACH` / `DETACH` / `KILL` 用它）。
     *
     * **只有一处用得上**：客户端自己重启、但执行端那边的会话还活着。
     * 正常握手路径下令牌由 `HELLO_OK` 自动带上，不需要调它。
     *
     * 返回 0 = 已接受；-1 = 长度不是 32 字节 / 不是合法 hex / 句柄无效。
     * 失败时调用方应当把存下来的那份**丢掉**（它已经不对了），
     * 而不是反复重试一个永远不会成功的值。
     */
    external fun nativeSessionImportToken(handle: Long, token: String): Int

    /**
     * 导出**整张会话令牌表**：每条会话一份自己的凭据。
     *
     * 上一个方法只管「本次连接那条自动会话」的令牌。这张表多出来的部分是
     * **主动新建**的会话（键 `0x78`）：它们各自有一份**自己的**令牌，不是
     * 握手那个。引擎只在内存里记这张表，客户端进程一死就没了——不落盘，
     * 用户新建的会话在杀掉 App 之后就附不回去（服务端回 `bad attach token`）。
     *
     * 格式与客户端 `SharedPreferences` 里的 `session_tokens` 完全一致：
     * 每行一条，`id:hex`，行间换行，**末尾不带换行**，按 id 排序
     * （同样内容每次导出字节一致，调用方才好比对「存下来的有没有变」）。
     *
     * 返回：**永远成功**。句柄无效、或者表为空，都返回**空串**
     * （调用方据此知道「没什么可存的」，这不是错误，别覆盖本地那份）。
     */
    external fun nativeSessionTokenTableExport(handle: Long): String

    /**
     * 把落盘过的整张表**合并**回引擎（同 id 覆盖，**绝不清空已有的**）。
     *
     * 「合并」这条是关键：握手时引擎里已经装着本次连接自动会话的令牌，
     * 导入不能把它冲掉。
     *
     * ⚠️ **时序**：必须在**握手之后、第一次 `ATTACH` 之前**调用。这张表的键
     * 是执行端下发的会话 id，晚于 attach 就白导了。
     *
     * 返回：`>= 0` 是收下的条数（可以是 0，全是坏行时）；`-1` 是句柄无效。
     * **逐行容错**：没有冒号、id 不是 32 位十六进制、hex 非法、令牌长度不是
     * 32 字节——这些行跳过，不因为一行脏数据把整张表丢掉。
     */
    external fun nativeSessionTokenTableImport(handle: Long, table: String): Int

    /** 把收到的 socket 字节喂进去，返回解析出多少个完整帧。 */
    external fun nativeFeed(handle: Long, data: ByteArray): Int

    /** 需要写回 socket 的字节。 */
    external fun nativeTakeOut(handle: Long): ByteArray

    /** 事件批次，格式见 [EventCodec]。 */
    external fun nativePoll(handle: Long): ByteArray

    /** 返回 1 表示流已失去同步，必须断开重连。 */
    external fun nativeFatal(handle: Long): Int
    external fun nativeFatalMessage(handle: Long): String

    /** 实际授予的会话模式：0 = exec，1 = shell。 */
    external fun nativeMode(handle: Long): Int
}
