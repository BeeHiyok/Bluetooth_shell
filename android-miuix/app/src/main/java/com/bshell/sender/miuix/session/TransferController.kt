package com.bshell.sender.miuix.session

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.bshell.sender.BshNative
import com.bshell.sender.R

/**
 * 速率 / ETA 估算器。
 *
 * **这套参数是从原版实测调出来的，别改**：
 *
 * * **8 秒窗口** —— 3 秒窗口时蓝牙的显示在 134~203 KB/s、预估在 50 秒~2 分 2 秒
 *   之间来回蹦（原版实测记录）。蓝牙本身是突发式的，窗口太短就是噪声；
 *   代价是对真实速度变化要 8 秒才反应过来。
 * * **EMA 0.8/0.2** —— 窗口已经摊平过一次，再套一层轻平滑压掉台阶。
 * * **不许用「相邻两次采样差分」** —— 单次调度的迟早会把结果放大成几倍跳变，
 *   显示出来就是数字乱闪（原版注释）。
 */
class RateEstimator {
    private val samples = ArrayDeque<Pair<Long, Long>>()
    private var rateBps = 0.0
    private var etaSecs = -1.0
    private var lastDisplayAt = 0L

    fun reset() {
        samples.clear()
        rateBps = 0.0
        etaSecs = -1.0
        lastDisplayAt = 0L
    }

    /**
     * 显示限频：**1 秒**。
     *
     * 采样可以很密（WiFi 300ms、蓝牙 4ms），但数字每几百毫秒跳一次人眼看到的就是「抖」。
     * 原版把它写成有副作用的函数（读的时候顺手推进 `lastDisplayAt`），这里改成
     * 「先问能不能刷、真要刷时再 commit」，避免 Compose 重组时被意外推进。
     */
    fun shouldRefresh(): Boolean = SystemClock.elapsedRealtime() - lastDisplayAt >= DISPLAY_INTERVAL_MS

    fun commitRefresh() {
        lastDisplayAt = SystemClock.elapsedRealtime()
    }

    /**
     * 喂一个样本并算出「速率 · 剩余时间」。
     *
     * **`done` 是「已完成的字节数」不是速率** —— 原版专门写了注释提醒，两个都是数字，
     * 极易传错（传错的后果是 ETA 完全没意义）。
     */
    fun suffix(done: Long, total: Long): String {
        val now = SystemClock.elapsedRealtime()
        samples.addLast(now to done)
        while (samples.size > 2 && now - samples.first().first > WINDOW_MS) samples.removeFirst()
        if (samples.size < 2) return ""

        val (t0, d0) = samples.first()
        val dt = (now - t0) / 1000.0
        // ★ 0.25 秒就出**第一个**粗估（原来卡 0.5 秒 ✗，用户要求"首个数调快"）
        // 代价：第一个数会偏（采样太短 ✓）—— 但后面每 1 秒都重算一次并且带着
        // EMA 平滑 ✓ 所以它很快就收敛 ✓ 比"盯着空白等一秒"体验好得多 ✓
        if (dt >= 0.25) {
            val windowed = (done - d0) / dt
            rateBps = if (rateBps <= 0.0) windowed else rateBps * 0.8 + windowed * 0.2
        }
        // 速率 <= 0 时**不显示**「剩 --」：那会让人以为卡住了
        if (rateBps <= 0.0) return ""

        val rateText = humanSize(rateBps.toLong()) + "/s"
        if (total <= 0 || done >= total) return rateText

        val raw = (total - done) / rateBps
        etaSecs = if (etaSecs < 0) raw else etaSecs * 0.8 + raw * 0.2
        return "$rateText · 剩 ${humanDuration(etaSecs.toLong())}"
    }

    companion object {
        private const val WINDOW_MS = 8000L
        private const val DISPLAY_INTERVAL_MS = 1000L

        /** 原版这里是硬编码中文 ✗ —— 英文界面会中英混排，所以搬进这里并由界面拼资源。 */
        fun humanDuration(secs: Long): String = when {
            secs < 60 -> "${secs}秒"
            secs < 3600 -> "${secs / 60}分${secs % 60}秒"
            else -> "${secs / 3600}时${(secs % 3600) / 60}分"
        }

        fun humanSize(bytes: Long): String = when {
            bytes >= 1024L * 1024 * 1024 -> "%.2f GB".format(bytes / 1024.0 / 1024 / 1024)
            bytes >= 1024L * 1024 -> "%.2f MB".format(bytes / 1024.0 / 1024)
            bytes >= 1024L -> "%.1f KB".format(bytes / 1024.0)
            else -> "$bytes B"
        }
    }
}

/** 传输身份。同一时间只能有一个（Rust 侧是全局单例，同时发起会被拒）。 */
enum class TransferPhase { IDLE, WIFI, BT_UPLOAD, BT_DOWNLOAD }

/**
 * WiFi 并行传输的控制器。
 *
 * **Rust 侧是全局单例**：`static TRANSFER` 里 `running` 为真就拒绝新请求，
 * 所以 UI 必须能表达「有在途传输 → 禁止再发起」。
 *
 * 进度靠**轮询**（300ms）而不是回调 —— `nativeTransferProgress()` 返回
 * `已传\t总数\t是否在跑\t错误` 四个字段，一次读完。
 *
 * 蓝牙那两条路（上传的 4ms 泵、下载的事件流）在下一轮，这里先只做 WiFi ——
 * 三条路彼此独立，分开做更容易验证。
 */
class TransferController(private val appContext: Context) {

    var phase by mutableStateOf(TransferPhase.IDLE)
        private set
    var done by mutableLongStateOf(0L)
        private set
    var total by mutableLongStateOf(0L)
        private set
    var error by mutableStateOf<String?>(null)
        private set
    var lastTarget by mutableStateOf("")
        private set
    var threads by mutableIntStateOf(1)
        private set
    var cancelling by mutableStateOf(false)
        private set

    private val rate = RateEstimator()
    private val main = Handler(Looper.getMainLooper())

    /** 进度文字，界面直接显示。 */
    var progressText by mutableStateOf("")
        private set

    private val poller = object : Runnable {
        override fun run() {
            pollWifi()
        }
    }

    private fun pollWifi() {
        val raw = runCatching { BshNative.nativeTransferProgress() }.getOrDefault("")
        val parts = raw.split("\t")
        if (parts.size >= 4) {
            done = parts[0].toLongOrNull() ?: 0L
            total = parts[1].toLongOrNull() ?: 0L
            val running = parts[2] == "1" || parts[2].equals("true", true)
            val err = parts[3].trim()

            if (rate.shouldRefresh()) {
                rate.commitRefresh()
                progressText = buildProgressText(err)
            }

            if (!running) {
                // 结束：有错误就显示错误，没有就是成功
                error = err.ifEmpty { null }
                phase = TransferPhase.IDLE
                cancelling = false
                progressText = if (err.isNotEmpty()) err else progressText
                return
            }
        }
        main.postDelayed(poller, POLL_INTERVAL_MS)
    }

    private fun buildProgressText(err: String): String {
        val percent = if (total > 0) (done * 100 / total).toInt().coerceIn(0, 100) else 0
        val head = appContext.getString(
            R.string.transfer_progress,
            RateEstimator.humanSize(done),
            RateEstimator.humanSize(total),
            percent,
            threads,
        )
        val suffix = if (err.isNotEmpty()) "" else rate.suffix(done, total)
        return if (suffix.isEmpty()) head else "$head\n$suffix"
    }

    /**
     * 发起一次 WiFi 传输。
     *
     * `threads` 是**上限**不是硬性条数：Rust 侧会算 `min(threads, total/128KiB)`
     * —— 每条连接都要一次 TCP 握手加一次 `FilePut` 往返，分到的数据还没握手开销大
     * 就纯亏（原版实测：4 MB 拆 64 条比 1 条慢三倍）。
     */
    fun startWifi(
        host: String,
        port: Int,
        token: String,
        localPath: String,
        remotePath: String,
        threads: Int,
        upload: Boolean,
    ) {
        if (phase != TransferPhase.IDLE) {
            error = appContext.getString(R.string.transfer_busy)
            return
        }
        this.threads = threads.coerceIn(1, 64)
        rate.reset()
        error = null
        cancelling = false
        done = 0
        total = 0
        lastTarget = if (upload) remotePath else localPath
        progressText = appContext.getString(R.string.transfer_running)

        val rc = runCatching {
            BshNative.nativeTransferStart(
                host.trim(), port, token, localPath, remotePath, this.threads, upload,
            )
        }.getOrDefault(-1)

        if (rc != 0) {
            // -1 = 上一个还在跑，或起线程失败
            error = appContext.getString(R.string.transfer_busy)
            progressText = error ?: ""
            return
        }
        phase = TransferPhase.WIFI
        main.removeCallbacks(poller)
        main.postDelayed(poller, POLL_INTERVAL_MS)
    }

    /**
     * 取消。
     *
     * **只打标记，不掐连接**：几十个连接可能各自正读着一块数据，硬掐会留下半截文件。
     * 每个 worker 在自己的**块边界**看到标记才收手 —— 已经写出去的都是完整块。
     */
    fun cancel() {
        if (phase == TransferPhase.IDLE) return
        cancelling = true
        progressText = appContext.getString(R.string.transfer_cancelling)
        val handled = runCatching { BshNative.nativeTransferCancel() }.getOrDefault(0)
        if (handled == 0) {
            // 没有在跑的传输，立即收尾
            phase = TransferPhase.IDLE
            cancelling = false
            main.removeCallbacks(poller)
        }
    }

    fun clear() {
        main.removeCallbacks(poller)
        phase = TransferPhase.IDLE
        cancelling = false
        error = null
    }

    companion object {
        private const val POLL_INTERVAL_MS = 300L
    }
}
/**
 * 给 adb 用的待办槽。
 *
 * **为什么需要它**：adb 驱动界面不可靠 —— `input text` 进不去输入框、弹窗坐标会变、
 * `uiautomator dump` 常常是旧快照（原版注释原话，他们还数过「连着三次让功能写完了但验不了」）。
 * 我这几轮正好把这段话复现了一遍：第 9 轮坐标飘、第 14/15 轮连系统文件选择器的层级都 dump 不出来。
 *
 * 所以留一条**不碰 UI** 的通道：Activity 在 `onResume` 里解析 Intent 参数填进这里，
 * 传输页消费一次就清空。参数名沿用原版（`bsh_local` / `bsh_remote` / `bsh_threads`），
 * 文档和习惯都不用改。
 *
 * ⚠️ **必须是 Compose 状态，不能是 `@Volatile`** ✗ —— 我第一版写的就是 `@Volatile`，
 * 注释里还理直气壮说「不需要触发重组」，结果 adb 触发的上传**一次都没跑起来**：
 * `LaunchedEffect(Unit)` 只在页面**第一次组合**时跑 ✓ 而 `HorizontalPager` 会把页面
 * 留在内存里 ✗ → 第二次触发时信填好了却**没人来取** ✗
 * （这是「脚本发了命令但什么都没发生」的典型 ✗ 只有真机验证能发现 ✓）
 */
object PendingTransfer {
    /** (本地路径, 远端路径, 线程数)；null 表示没有待办。 */
    var upload by mutableStateOf<Triple<String, String, Int>?>(null)

    /** (远端路径, 线程数)；下载用。 */
    var download by mutableStateOf<Pair<String, Int>?>(null)

    /** adb 的 `bsh_action=report` 之类：让界面回一行状态到 logcat，便于脚本判断。 */
    var reportRequested by mutableStateOf(false)
}