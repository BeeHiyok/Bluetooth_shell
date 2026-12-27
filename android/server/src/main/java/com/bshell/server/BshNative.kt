package com.bshell.server

/**
 * Rust 执行核（`libbshell_androidd.so`）的 JNI 桥。
 *
 * 函数表下标、字符串/字节数组的编解码都在 `bshell-jni` 里，
 * 和发送端共用同一份，避免两边的下标跑偏。
 *
 * 这个类只做类型转换，不含逻辑；真正的会话在 `bshell_core::serve` 里。
 *
 * 注意：`object` 本身已经是单例，所以常量和解析函数直接放在里面，
 * 不能再套一层 `companion object`。
 */
internal object BshNative {

    init {
        System.loadLibrary("bshell_androidd")
    }

    /** 新建一个服务端实例，返回句柄。 */
    external fun nativeServerNew(): Long

    /** 释放实例。会先把会话关掉，让子进程收尾。 */
    external fun nativeServerFree(handle: Long)

    /**
     * 探测本机能否拿到 root。
     *
     * **会阻塞**（Magisk 首次授权会弹窗等用户点确认），必须在后台线程调用。
     *
     * 返回三段用 `\u0001` 分隔：`可用(0/1)`、`su 路径`、`说明`。
     */
    external fun nativeProbeRoot(): String

    /** 设置日志文件路径；空串表示不落盘。 */
    external fun nativeServerSetLog(handle: Long, path: String): Int

    /**
     * 配置并启动一次会话。
     *
     * @param asRoot 用 `su -c` 执行，而不是应用自己的 UID
     * @param suPath 探测到的 `su` 路径；空串则用 PATH 里的 `su`
     * @param mode   0 = auto，1 = exec，2 = shell
     * @param cwd    工作目录；空串则用默认值
     */
    external fun nativeServerStart(
        handle: Long,
        token: String,
        asRoot: Boolean,
        suPath: String,
        mode: Int,
        cwd: String,
        useShizuku: Boolean,
        rishPath: String,
    ): Int

    /** 把蓝牙收到的字节喂给会话，返回吃进去的字节数。 */
    external fun nativeServerFeed(handle: Long, data: ByteArray): Int

    /** 告诉会话对端断开了，`serve()` 会杀掉子进程并收尾。 */
    external fun nativeServerFeedEof(handle: Long)

    /** 取走要写回蓝牙的字节；永不阻塞，没数据就是空数组。 */
    external fun nativeServerTakeOut(handle: Long): ByteArray

    /** 还有多少字节等着写回去。 */
    external fun nativeServerOutLen(handle: Long): Int

    /** 0 = 未开始，1 = 运行中，2 = 已结束。 */
    external fun nativeServerStatus(handle: Long): Int

    /** 会话统计，三段用 `\u0001` 分隔；还没结束就是空串。 */
    external fun nativeServerStats(handle: Long): String

    /** 主动结束会话。 */
    external fun nativeServerClose(handle: Long)

    /** 执行核版本号。 */
    external fun nativeServerVersion(): String

    // -----------------------------------------------------------------------
    // 保活会话（v2）
    //
    // 会话活在**执行端**而不是连接上：断开 = 脱附（会话照跑），
    // 重连 = 附回去并补齐断线期间的输出，只有 SESSION_KILL 才真的结束。
    // -----------------------------------------------------------------------

    /**
     * 设置保活会话落在哪儿。
     *
     * [dir] 是**父**目录（这里传 App 的 `filesDir`）：执行核会在它下面建
     * `sessions/`，日志落到 `<dir>/sessions/<id>.log`。
     *
     * [ringBytes] 传 0 = 用执行核默认的 512 KiB。**这是唯一的一个上限**：
     * 会话数量、日志文件大小都不设上限（用户明确要求）。
     */
    external fun nativeServerSetSessions(handle: Long, dir: String, ringBytes: Int): Int

    /**
     * 配一次**进程级**的保活会话表。
     *
     * 三条通道（蓝牙终端 / WiFi 文件 8899 / WiFi 终端 8900）必须**共用同一张表**，
     * 否则文件通道看不到终端会话。表挂在进程上，所以谁起监听都先调它。
     *
     * 返回 1 = 这次真的把表建出来了（第一次），0 = 表已经在了（只更新了开关）。
     * **表一旦建出来就活到进程结束**：服务 stop/start 不重建，
     * 重建就等于把里面的会话扔了。
     */
    external fun nativeSessionsConfigure(
        dir: String,
        keepalive: Boolean,
        noKeepalivePrivileged: Boolean,
        logPath: String,
    ): Int

    /**
     * 存活会话的汇总，`\u0001` 分隔：
     * `boot, count, log_bytes, ring_bytes, attached, keepalive, no_keepalive_privileged, dir`。
     */
    external fun nativeSessionsSummary(): String

    /** 每个会话一行 `key=value`；没有会话就是空串。 */
    external fun nativeSessionsLines(): String

    /** [SESSION_STATE_LOST] 或 [SESSION_STATE_PRESENT]。 */
    external fun nativeSessionsLiveness(): Int

    /** **手动**结束全部会话（「一键清理」），返回清掉了几个。 */
    external fun nativeSessionsKillAll(): Int

    /** 结束全部 root / Shizuku 会话，返回清掉了几个。 */
    external fun nativeSessionsKillPrivileged(): Int

    /**
     * 一条链路断了。按开关决定要不要顺手清掉特权会话。
     *
     * 返回 -1 = 开关没开（没动手）；>= 0 = 动了手，这是清掉的个数。
     */
    external fun nativeSessionsLinkClosed(peer: String): Int

    // -----------------------------------------------------------------------
    // WiFi 通道
    //
    // 和蓝牙那条会话完全独立、可以同时开着：蓝牙接一个对端，
    // WiFi 同时接很多条——客户端多开连接就是「多线程传文件」。
    // -----------------------------------------------------------------------

    /** 开 WiFi 监听（`port` 传 0 让系统挑）。返回实际端口，失败返回 0。 */
    external fun nativeWifiStart(
        handle: Long,
        token: String,
        asRoot: Boolean,
        suPath: String,
        mode: Int,
        cwd: String,
        port: Int,
        useShizuku: Boolean,
        rishPath: String,
    ): Int

    /** 停掉 WiFi 监听。 */
    external fun nativeWifiStop(handle: Long)

    /** 当前 WiFi 端口，0 = 没在跑。 */
    external fun nativeWifiPort(handle: Long): Int

    /** 当前活着的 WiFi 连接数。 */
    external fun nativeWifiConnections(handle: Long): Int

    /**
     * 把本机 IPv4 地址（逗号分隔）和 WiFi 端口报给 Rust。
     *
     * Rust 标准库没有网卡枚举，只能 Kotlin 算好。握手时随 `NetInfo`
     * 转给客户端，用户连上蓝牙就自动拿到 WiFi 地址。
     */
    external fun nativeSetNet(addrsCsv: String, port: Int, terminalPort: Int)

    /**
     * 报上本机蓝牙名和地址。
     *
     * 客户端用 IP 直连时不知道对面是哪台机器，靠这个把设备行显示成真实
     * 设备名和蓝牙地址。地址读不到就传空串——**不传假值**。
     */
    external fun nativeSetDeviceIdentity(name: String, address: String)

    /** 开 WiFi **终端**通道（0 = 让系统挑端口）。返回实际端口，<=0 表示失败。 */
    external fun nativeWifiTerminalStart(handle: Long, port: Int): Int

    external fun nativeWifiTerminalStop(handle: Long)

    /** 终端通道端口，0 = 没开。 */
    external fun nativeWifiTerminalPort(handle: Long): Int

    // -----------------------------------------------------------------------
    // 常量与解析（和 Rust 侧的 STATUS_* / 统计格式对应）
    // -----------------------------------------------------------------------

    const val STATUS_IDLE = 0
    const val STATUS_RUNNING = 1
    const val STATUS_FINISHED = 2

    // -----------------------------------------------------------------------
    // 保活会话的状态口径
    //
    // 客户端要能分清两件**完全不同**的事，不能都看到「一片安静」：
    //
    //  * **链路断了** —— 会话还在执行端跑着，重连附回去就行
    //  * **会话没了** —— 解释器真的退出了，或者执行端整个重启过，附不回去了
    //
    // 后面这种（比如前台服务被系统回收、App 被更新重启）**不做任何自动恢复**
    // —— 那会造假。如实报 LOST，并把 [Sessions.boot] 一起报上去：
    // 客户端凭它区分「会话被结束了」和「执行端重启过」。
    // -----------------------------------------------------------------------

    /** 表是空的：没有会话可附。**不是错误，是一个明确的事实。** */
    const val SESSION_STATE_LOST = 0

    /** 表里有会话，至少有一个附得回去。 */
    const val SESSION_STATE_PRESENT = 1

    /**
     * 协议里「这个会话 id 已经不在了」用的错误码。
     *
     * 就是 `ErrorCode::NotFound`（4）——**不新增码**，免得 v1 客户端读到
     * 不认识的数字。执行核在 `SESSION_ATTACH` 找不到会话时回的就是它。
     */
    const val ERROR_SESSION_GONE = 4

    /** root 探测结果。 */
    data class RootProbe(
        val available: Boolean,
        val suPath: String,
        val detail: String,
        /** root 管理器名字：Magisk / KernelSU / APatch；认不出来就是空串。 */
        val manager: String = "",
        /** 管理器的版本码，比如 Magisk 27001、KernelSU 32602。 */
        val version: String = "",
    )

    fun parseRootProbe(raw: String): RootProbe {
        val parts = raw.split('\u0001')
        return RootProbe(
            available = parts.getOrNull(0) == "1",
            suPath = parts.getOrNull(1).orEmpty(),
            detail = parts.getOrNull(2).orEmpty(),
            manager = parts.getOrNull(3).orEmpty(),
            version = parts.getOrNull(4).orEmpty(),
        )
    }

    /** 会话统计。 */
    data class Stats(val commands: Long, val denied: Long, val bytesOut: Long, val authenticated: Boolean)

    fun parseStats(raw: String): Stats? {
        if (raw.isBlank()) return null
        val parts = raw.split('\u0001')
        return Stats(
            commands = parts.getOrNull(0)?.toLongOrNull() ?: 0L,
            denied = parts.getOrNull(1)?.toLongOrNull() ?: 0L,
            bytesOut = parts.getOrNull(2)?.toLongOrNull() ?: 0L,
            // 老版本不带这个字段时按「通过」处理：宁可少报一次失败，
            // 也不要把正常会话说成鉴权失败。
            authenticated = parts.getOrNull(3)?.let { it != "0" } ?: true,
        )
    }

    /**
     * 存活会话的汇总。
     *
     * 字段顺序由 Rust 侧 `SessionState::to_payload` 固定，**只能往后追加**。
     * 少字段时按「没有」处理而不是报错——上报本身不该把服务带崩。
     */
    data class Sessions(
        /**
         * 本进程的开机号（8 位十六进制）。
         *
         * 客户端凭它区分两件事：`boot` 没变而会话 id 没了 = **会话真的结束了**；
         * `boot` 变了 = **执行端重启过**，之前那些会话一个都不可能还在。
         * 没有它就只能在「表是空的」面前瞎猜。
         */
        val boot: String,
        val count: Int,
        /** 所有会话日志的字节数之和。日志**不设上限**，这里只是报大小。 */
        val logBytes: Long,
        /** 所有会话内存 ring 的字节数之和（每个默认上限 512 KiB）。 */
        val ringBytes: Long,
        /** 现在有客户端附着的会话数。 */
        val attached: Int,
        /** 「会话保活」总开关。 */
        val keepalive: Boolean,
        /** 「特权（root / Shizuku）会话不保活」。 */
        val noKeepalivePrivileged: Boolean,
        /** 会话目录（执行核会在它下面建 `sessions/`）。 */
        val dir: String,
    ) {
        /**
         * 客户端能直接用的那条结论，见 [SESSION_STATE_LOST]。
         *
         * 常量写成 `BshNative.` 限定的形式：`Sessions` 是这个 object 的
         * **嵌套类**（不是 `inner`），不带限定名引用外层 object 的成员不保险。
         */
        val state: Int
            get() = if (count == 0) BshNative.SESSION_STATE_LOST else BshNative.SESSION_STATE_PRESENT
    }

    fun parseSessions(raw: String): Sessions {
        val parts = raw.split('\u0001')
        return Sessions(
            boot = parts.getOrNull(0).orEmpty(),
            count = parts.getOrNull(1)?.toIntOrNull() ?: 0,
            logBytes = parts.getOrNull(2)?.toLongOrNull() ?: 0L,
            ringBytes = parts.getOrNull(3)?.toLongOrNull() ?: 0L,
            attached = parts.getOrNull(4)?.toIntOrNull() ?: 0,
            // 拿不到就按**默认口径**走（保活开、特权也保活），
            // 而不是按「关」——默认值是开，报成关会让人以为开关没生效。
            keepalive = parts.getOrNull(5)?.let { it != "0" } ?: true,
            noKeepalivePrivileged = parts.getOrNull(6)?.let { it != "0" } ?: false,
            dir = parts.getOrNull(7).orEmpty(),
        )
    }
}
