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
import com.bshell.sender.ShellLink

/**
 * 蓝牙上传（泵模型）。
 *
 * **和 WiFi 那条路的根本区别**：蓝牙复用**当前会话那条 RFCOMM** ✗ 所以它离不开 `ShellLink`
 * （WiFi 是另开 TCP 自己握手 ✓ 所以 `TransferController` 那套能独立存在 ✓）。
 *
 * 时序照抄原版（每一步都有实测理由，见 docs/transfer-spec.md §1.2）：
 *
 * 1. `nativeFileBeginUpload(handle, localPath, remoteName)` → 返回 size；`< 0` 取 `nativeFileLastError()`
 * 2. **4ms 泵**：`rc = nativeFilePump(h)` → **`link.flushPending()`** → `nativeFileProgress()`
 *    * **顺序不能反** ✗ —— 先推后写 ✓ 反了队列会涨到高水位、泵把自己卡住 ✓
 *    * 为什么必须自己 flush ✗：读循环正阻塞在 `input.read()` 上（上传时对端不吭声 ✓）
 *      指望它顺手 flush 会直接卡死 ✓
 * 3. `rc == 0 && finished` 之后还要**等 `outboxLen() == 0`** ✗
 *    —— 否则用户以为传完了、其实最后几块还在内存里 ✓
 * 4. 取消：只置标记 → `nativeFileReset()` → 收尾 ✓ **不关连接** ✗
 *    （用户取消的是这次传输 ✓ 不是这个会话 ✓）
 *
 * 进度轮询 4ms 是原版值 ✓ 但**显示**仍走 `RateEstimator` 的 1 秒限频 ✓（采样密、显示疏 ✓）
 */
class BluetoothUpload(private val appContext: Context) {

    var running by mutableStateOf(false)
        private set
    var done by mutableLongStateOf(0L)
        private set
    var total by mutableLongStateOf(0L)
        private set
    var progressText by mutableStateOf("")
        private set
    var error by mutableStateOf<String?>(null)
        private set
    var lastTarget by mutableStateOf("")
        private set

    private val rate = RateEstimator()
    private val main = Handler(Looper.getMainLooper())

    private var link: ShellLink? = null
    private var cancelled = false

    private val pump = object : Runnable {
        override fun run() {
            val l = link ?: return finish(null)
            if (cancelled) return finish(appContext.getString(R.string.transfer_cancelled))

            val h = runCatching { l.engineHandle() }.getOrDefault(0L)
            if (h == 0L) return finish(appContext.getString(R.string.transfer_link_lost))

            val rc = runCatching { BshNative.nativeFilePump(h) }.getOrDefault(-1)
            // 顺序：先推再写（见类注释第 2 条）
            runCatching { l.flushPending() }

            val raw = runCatching { BshNative.nativeFileProgress() }.getOrDefault("")
            val parts = raw.split("\t")
            if (parts.size >= 3) {
                done = parts[0].toLongOrNull() ?: 0L
                total = parts[1].toLongOrNull() ?: 0L
                val finished = parts[2] == "1" || parts[2].equals("true", true)
                if (rate.shouldRefresh()) {
                    rate.commitRefresh()
                    progressText = buildText()
                }
                if (rc < 0) {
                    val why = runCatching { BshNative.nativeFileLastError() }.getOrDefault("")
                    return finish(why.ifBlank { appContext.getString(R.string.transfer_cancelled) })
                }
                if (rc == 0 && finished) {
                    // 背压收尾：队列没排空就再等一会儿（见类注释第 3 条）
                    val left = runCatching { l.outboxLen() }.getOrDefault(0)
                    if (left > 0) {
                        main.postDelayed(this, DRAIN_RECHECK_MS)
                        return
                    }
                    return finish(null)
                }
            }
            main.postDelayed(this, PUMP_INTERVAL_MS)
        }
    }

    private fun buildText(): String {
        val percent = if (total > 0) (done * 100 / total).toInt().coerceIn(0, 100) else 0
        val head = appContext.getString(
            R.string.transfer_progress_bt,
            RateEstimator.humanSize(done),
            RateEstimator.humanSize(total),
            percent,
        )
        val suffix = rate.suffix(done, total)
        // 速度与剩余时间单独一行（用户 2026-10-04 要的）✓
        return if (suffix.isEmpty()) head else "$head\n$suffix"
    }

    /** 发起上传。`remoteName` 必须是**文件路径/文件名** ✗ 不能是目录（那会建出 0 字节文件 ✓）。 */
    fun start(session: ShellLink, localPath: String, remoteName: String) {
        if (running) {
            error = appContext.getString(R.string.transfer_busy)
            return
        }
        link = session
        cancelled = false
        error = null
        done = 0
        total = 0
        rate.reset()
        lastTarget = remoteName
        progressText = appContext.getString(R.string.transfer_running)

        val h = runCatching { session.engineHandle() }.getOrDefault(0L)
        if (h == 0L) {
            error = appContext.getString(R.string.transfer_link_lost)
            progressText = error ?: ""
            return
        }
        val size = runCatching { BshNative.nativeFileBeginUpload(h, localPath, remoteName) }
            .getOrDefault(-1L)
        if (size < 0) {
            val why = runCatching { BshNative.nativeFileLastError() }.getOrDefault("")
            error = why.ifBlank { appContext.getString(R.string.transfer_link_lost) }
            progressText = error ?: ""
            return
        }
        total = size
        running = true
        main.removeCallbacks(pump)
        main.post(pump)
    }

    fun cancel() {
        if (!running) return
        cancelled = true
        progressText = appContext.getString(R.string.transfer_cancelling)
    }

    private fun finish(err: String?) {
        main.removeCallbacks(pump)
        runCatching { BshNative.nativeFileReset() }
        running = false
        cancelled = false
        error = err
        progressText = if (err != null) {
            err
        } else {
            appContext.getString(R.string.transfer_done_bt, lastTarget)
        }
        link = null
    }

    /** 供界面在传输中显示速率用（还没做独立进度条时至少能查一眼）。 */
    fun elapsedHint(): Long = SystemClock.elapsedRealtime()

    private companion object {
        /** 原版值：4ms。蓝牙是突发式的，泵要跟得上，但**显示**另有 1 秒限频。 */
        const val PUMP_INTERVAL_MS = 4L

        /** 队列没排空时的复查间隔（原版 20ms）。 */
        const val DRAIN_RECHECK_MS = 20L
    }
}
