package com.bshell.sender

import java.nio.ByteBuffer
import java.nio.ByteOrder

/** 会话里发生的某一件事。 */
sealed class ShellEvent {
    /**
     * 握手通过。
     *
     * @param mode 服务端实际授予的模式（0 = exec，1 = shell）
     * @param summary Rust 引擎给的 `key=value` 字段串，由界面翻译成中文标签
     */
    data class HelloOk(val mode: Int, val summary: String) : ShellEvent()

    /**
     * 输出块。
     *
     * 这里传的是**原始字节**而不是 String：终端要的是逐字节精确的流，
     * 用 UTF-8 解码会把 `cat` 出来的二进制、以及被拆包的多字节汉字弄坏。
     *
     * @param isError stderr（终端模式下 PTY 已经把两路合并了）
     */
    class Output(val id: Int, val bytes: ByteArray, val isError: Boolean) : ShellEvent() {
        override fun equals(other: Any?): Boolean =
            other is Output && id == other.id && isError == other.isError &&
                bytes.contentEquals(other.bytes)

        override fun hashCode(): Int = (id * 31 + bytes.contentHashCode()) * 31 + isError.hashCode()
    }

    /** 命令结束。[flags] 是 ExitFlags 位标记。 */
    data class Exit(val id: Int, val code: Int, val flags: Int) : ShellEvent()

    /** 请求被拒绝或服务端失败。[code] 是协议里的错误码。 */
    data class Failure(val id: Int, val code: Int, val message: String) : ShellEvent()

    /** 字节流损坏，必须断开重连。 */
    data class ProtocolError(val message: String) : ShellEvent()

    /** 保活探测的应答。 */
    data class Pong(val id: Int) : ShellEvent()

    /** 对端返回的目录内容（文本格式，见 BluetoothShellLink.Listener.onFileList）。 */
    data class FileList(val text: String) : ShellEvent()

    /** 从对端收到的文件数据块（蓝牙下载用）。 */
    class FileData(val bytes: ByteArray) : ShellEvent()

    /** 对端把文件发完了。 */
    data class FileEnd(val ok: Boolean, val detail: String) : ShellEvent()

    /** 服务端的网络信息：`"端口\t地址1\t地址2..."`。 */
    data class NetInfo(val text: String) : ShellEvent()

    /** 文件操作成功：`"大小\t偏移\t路径"`。 */
    data class FileOk(val text: String) : ShellEvent()

    /**
     * 中途切换执行身份成功。
     *
     * @param elevate 新的身份（0 普通 / 1 root / 2 Shizuku）
     * @param shell 服务端现在真正在用的解释器
     */
    data class ElevateOk(val elevate: Int, val shell: String) : ShellEvent()

    /**
     * 会话元数据（`KIND_SESSION_INFO = 13`）。**这一条承载三种东西**：
     *
     * 1. `SESSION_LIST` 的应答（用户点了「会话」）：多行，每行一个会话
     * 2. 执行端主动单发的 `SESSION_INFO`（例如刚建好一个会话）
     * 3. `SESSION_OK`（附身 / 脱附 / 结束的确认）：**单行**
     *    `id \t next_seq \t attached`
     *
     * ⚠️ 第 3 种和第 1、2 种**共用同一个 kind** —— 这是 core 侧
     * `engine.rs` 的实现细节（`Message::SessionOk` 也编成了
     * `EventKind::SessionInfo`），不是这里的疏忽。客户端只能照它编。
     * 要分开就得动 core + proto，本轮不改。
     *
     * @param count 这条事件带了几行会话（`SESSION_LIST` 的应答里就是会话个数；
     *              单发 / `SESSION_OK` 时是 1；**0 = 一台在线的都没有**，
     *              界面据此把列表清空，而不是以为"没收到回复"）。
     *              ⚠️ `SESSION_OK` 那条的 `code` 是 **attached 位**（0/1），
     *              不是会话个数——见 payload 形状。
     * @param text 制表符分隔的文本：
     *
     *             `SESSION_LIST` 应答：第一行是 `boot=<执行端启动标识>`，
     *             之后每个会话一行，字段次序固定：
     *             `id \t created_at \t last_activity \t elevate(0/1/2) \t
     *              cols \t rows \t attached(0/1) \t log_bytes \t ring_bytes \t
     *              total_seq \t ring_start_seq \t log_start_seq \t log_path`
     *
     *             `SESSION_OK`：单行 `id \t next_seq \t attached`。
     *
     *             字段次序以 `engine.rs` 的 `encode_session_info` 为准
     *             （**13 个字段**）。时间戳是 **Unix 秒**，界面要毫秒自己乘 1000；
     *             `log_path` 可能是空串 = 这个会话没落盘，界面退化成
     *             「只有内存回放」。
     *
     *             为什么是文本：它就在 JNI 边界上，文本在 `adb logcat` 里能直接看，
     *             和现有的 `NET_INFO` / 文件列表事件一个风格。
     *
     *             解析请用 [splitSessionLines] / [parseSessionInfo]，别自己切。
     */
    data class SessionInfo(val count: Int, val text: String) : ShellEvent()

    /**
     * 会话输出块（`KIND_SESSION_REPLAY = 14`），回放和实时转发都走它。
     *
     * @param correlationId 这条消息的**关联 id**（会话类消息恒为 0）。
     *   ⚠️ **不是会话 id** —— 会话 id 不在事件里，用 [ShellLink.attachedSessionId]。
     * @param seqStart 这一块的**起始字节序号**（执行端对齐之后的实际起点，
     *   不是客户端请求的那个）。它是 64 位序号的**低 32 位**——线格式里
     *   `code` 只有 4 字节，所以超过 4 GiB 输出之后会回绕
     *   （见 `engine.rs` 的 `Event::replay_seq_start`）。
     *   需要完整 64 位时以 `SESSION_INFO` 那条文本里的 `total_seq` 为准。
     * @param bytes 原始字节；**为空 = 纯定位标记**：执行端在回放开头发一条，
     *   客户端据此判断「断线期间有没有丢一段」（`seqStart` 比请求的大 = 丢了）。
     */
    class SessionReplay(
        val correlationId: Int,
        val seqStart: Long,
        val bytes: ByteArray,
    ) : ShellEvent() {
        override fun equals(other: Any?): Boolean =
            other is SessionReplay && correlationId == other.correlationId &&
                seqStart == other.seqStart && bytes.contentEquals(other.bytes)

        override fun hashCode(): Int =
            (correlationId * 31 + seqStart.hashCode()) * 31 + bytes.contentHashCode()
    }

    /**
     * 会话没了（`KIND_SESSION_GONE = 15`）：被杀掉，或者解释器自己退出了。
     *
     * 界面收到它要把自己记的「上次会话」清掉，否则下次重连会去附一个
     * 不存在的会话。
     */
    data class SessionGone(val id: String) : ShellEvent()

    companion object {
        /**
         * 把 [SessionInfo] 的文本切成一行行会话描述。
         *
         * 第一行是 `boot=...`（执行端的启动标识），**不是会话**，这里剔掉。
         * 空行也剔掉（空列表时 `text` 只有那一行 `boot=`）。
         *
         * ⚠️ `SESSION_OK` 那条单行文本**也会被原样返回**（它不是 `boot=` 开头）
         * ——那种情况下调用方拿到的就是 `id \t next_seq \t attached` 一行。
         */
        fun splitSessionLines(text: String): List<String> =
            text.lineSequence().filter { it.isNotBlank() && !it.startsWith(BOOT_PREFIX) }.toList()

        /**
         * 把一行会话描述解析成字段数组（**不做类型转换**，只是按 TAB 切）。
         *
         * 返回长度不足时按"字段缺失"处理——调用方取的时候给默认值，
         * 别让一条老执行端发来的短行把整个列表搞崩。
         */
        fun parseSessionInfo(line: String): List<String> = line.split('\t')

        /** `SESSION_INFO` 里那一行执行端启动标识的前缀。 */
        const val BOOT_PREFIX = "boot="
    }
}

/**
 * 解析 Rust 侧 `Engine::encode_events` 产出的事件批次。
 *
 * 线格式（大端），两边各有一份测试锁住这个约定：
 * ```
 * u32 count
 * 重复 count 次：
 *   u8  kind
 *   u32 id
 *   i32 code
 *   u8  flags
 *   u32 payload_len
 *   payload 字节
 * ```
 */
object EventCodec {
    const val KIND_HELLO_OK = 0
    const val KIND_STDOUT = 1
    const val KIND_STDERR = 2
    const val KIND_EXIT = 3
    const val KIND_ERROR = 4
    const val KIND_PONG = 5
    const val KIND_PROTOCOL_ERROR = 6
    /** 文件相关事件（和 Rust 侧 `EventKind` 的数值一一对应）。 */
    const val KIND_FILE_OK = 7
    const val KIND_FILE_DATA = 8
    const val KIND_FILE_END = 9
    const val KIND_FILE_LIST_OK = 10
    const val KIND_NET_INFO = 11
    /** 中途切换身份成功：`code` 是新身份，`payload` 是解释器描述。 */
    const val KIND_ELEVATE_OK = 12

    /**
     * 会话元数据（`SESSION_LIST` 的应答，或执行端主动单发的一条 `SESSION_INFO`）。
     *
     * `payload` 是**制表符分隔的文本**，见 [ShellEvent.SessionInfo]；
     * `code` 是这条事件里带了几行会话（0 = 一台在线的都没有）。
     */
    const val KIND_SESSION_INFO = 13

    /**
     * 会话输出（回放或实时）。
     *
     * `payload` 是**原始字节**（终端要逐字节精确，解码会把二进制和拆包的
     * 多字节汉字弄坏）；`code` 是这一块的起始序号 `seq_start`。
     * `payload` 为空 = **纯定位标记**，见 [ShellEvent.SessionReplay]。
     */
    const val KIND_SESSION_REPLAY = 14

    /** 会话没了（被杀 / 解释器自己退出）：`payload` 是会话 id。 */
    const val KIND_SESSION_GONE = 15

    /** 退出标记，对应 `bshell_proto::ExitFlags`。 */
    const val FLAG_KILLED = 0x01
    const val FLAG_TIMED_OUT = 0x02

    fun parse(blob: ByteArray): List<ShellEvent> {
        // 空批次表示「什么都没发生」，这是约定好的编码。
        if (blob.isEmpty()) return emptyList()

        val buffer = ByteBuffer.wrap(blob).order(ByteOrder.BIG_ENDIAN)
        val count = buffer.int
        val events = ArrayList<ShellEvent>(count)
        repeat(count) {
            val kind = buffer.get().toInt()
            val id = buffer.int
            val code = buffer.int
            val flags = buffer.get().toInt()
            val length = buffer.int
            val payload = ByteArray(length)
            buffer.get(payload)
            // 只有真正是文本的几种事件才解码；输出保持原始字节。
            val text = String(payload, Charsets.UTF_8)
            events.add(
                when (kind) {
                    KIND_HELLO_OK -> ShellEvent.HelloOk(code, text)
                    KIND_STDOUT -> ShellEvent.Output(id, payload, isError = false)
                    KIND_STDERR -> ShellEvent.Output(id, payload, isError = true)
                    KIND_EXIT -> ShellEvent.Exit(id, code, flags)
                    KIND_ERROR -> ShellEvent.Failure(id, code, text)
                    KIND_PONG -> ShellEvent.Pong(id)
                    KIND_PROTOCOL_ERROR -> ShellEvent.ProtocolError(text)
                    // 文件事件目前只用到「目录内容」；FILE_OK/DATA/END 走的是
                    // 上传那条同步循环，不经过这里。
                    KIND_FILE_LIST_OK -> ShellEvent.FileList(text)
                    // 下载：数据保持原始字节，结束事件带原因。
                    KIND_FILE_DATA -> ShellEvent.FileData(payload)
                    KIND_FILE_END -> ShellEvent.FileEnd(ok = true, detail = "")
                    KIND_NET_INFO -> ShellEvent.NetInfo(text)
            KIND_ELEVATE_OK -> ShellEvent.ElevateOk(code, text)
                    KIND_FILE_OK -> ShellEvent.FileOk(text)
                    // 会话保活（v2）。
                    //
                    // ⚠️ 13 这个 kind 承载**三种**东西（core 侧就是这么编的）：
                    //   * `SESSION_LIST` 的应答：`boot=...` + 每个会话一行
                    //   * 单发的 `SESSION_INFO`：一行 13 个字段
                    //   * `SESSION_OK`：单行 `id \t next_seq \t attached`
                    // 事件类不对它们再做区分——**payload 原样交给上层**，
                    // 由 SessionApi 那层按形状解析。少一层猜测就少一处漂移。
                    KIND_SESSION_INFO -> ShellEvent.SessionInfo(code, text)
                    // SESSION_REPLAY 必须保持**原始字节**，绝不能走上面那个
                    // `text`（解码会把二进制和拆包的多字节汉字弄坏）；
                    // 起始序号在 code 里，不是 payload 前缀。
                    //
                    // ⚠️ 这里的 `correlationId` 是**关联 id**，不是会话 id ✗ ——
                    // 引擎那条事件的 id 是消息信封的关联 id（会话类消息恒为 0），
                    // 会话 id 不在事件里，只走 `SESSION_INFO` 的文本。
                    // 要用会话 id 请取 [ShellLink.attachedSessionId]。
                    KIND_SESSION_REPLAY -> ShellEvent.SessionReplay(
                        correlationId = id,
                        seqStart = (code.toLong() and 0xFFFF_FFFFL),
                        bytes = payload,
                    )
                    // SESSION_GONE 的 payload 就是会话 id。
                    KIND_SESSION_GONE -> ShellEvent.SessionGone(text)
                    // 未知类型说明两边版本不一致，当成协议错误报出来，
                    // 而不是悄悄丢掉。
                    else -> ShellEvent.ProtocolError("unknown event kind $kind")
                }
            )
        }
        return events
    }
}
