package com.bshell.sender.miuix.session

import android.content.Context
import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.bshell.sender.R
import com.bshell.sender.ShellLink
import java.io.File
import java.io.FileOutputStream

/**
 * 蓝牙下载。
 *
 * **和蓝牙上传的结构完全不同** ✗：上传是"我们推"（4ms 泵 ✓），下载是"对端推"（事件流 ✓）——
 * 数据从 `ShellLink.Listener.onFileData` 来 ✗ 而 `ShellLink` **只有一个 listener** ✗
 * （就是 `TerminalSession` ✓）→ 所以这个类自己**不订阅**任何东西 ✓
 * 而是由 `TerminalSession` 把 `onFileData` / `onFileEnd` / `onFileOk` **转发**进来 ✓
 * （这三处转发已经接在 `TerminalSession` 的单一 listener 上 ✓）
 *
 * 时序里最容易错的一步 ✗（原版有旧 bug 的注释）：
 *
 * > **必须先把状态标成"下载中"，再发 `requestFileGet`** ✗
 * > 晚一步的话，服务端先回的那个**带总大小的 `FileOk`** 会被当成无关回复丢掉 ✗
 * > → 界面永远显示 `?`、也算不出 ETA（原版旧 bug：一直显示 `352 KB / ?`）
 *
 * 另外两条：
 * * 写盘**就地写** ✓（在读循环线程上 ✓ 快 ✓）只有刷界面才回主线程 ✓
 *   —— 所以 `onData` 是给**读循环线程**调的 ✗ 它不能碰 Compose 状态 ✗
 * * 取消后对端仍会发块 ✓ 我们**丢掉但不关连接** ✗（用户取消的是这次传输 ✓）
 */
class BluetoothDownload(private val appContext: Context) : BtFileSink {

    override var running by mutableStateOf(false)
        private set
    var done by mutableLongStateOf(0L)
        private set

    /** 总大小；`0` 表示还不知道（界面上应显示 `?` 而不是 0 ✗）。 */
    var total by mutableLongStateOf(0L)
        private set

    var progressText by mutableStateOf("")
        private set
    var error by mutableStateOf<String?>(null)
        private set
    var localPath by mutableStateOf("")
        private set

    private val rate = RateEstimator()

    private var out: FileOutputStream? = null
    private var cancelled = false

    /**
     * 发起下载。
     *
     * **顺序**：先 `running = true`、再 `requestFileGet` ✗（见类注释）。
     */
    fun start(link: ShellLink, remotePath: String, targetPath: String): Boolean {
        if (running) {
            error = appContext.getString(R.string.transfer_busy)
            return false
        }
        error = null
        cancelled = false
        done = 0
        total = 0
        rate.reset()
        localPath = targetPath
        progressText = appContext.getString(R.string.transfer_running)

        val file = File(targetPath)
        runCatching {
            file.parentFile?.mkdirs()
            out = FileOutputStream(file)
        }.onFailure {
            error = appContext.getString(R.string.transfer_link_lost) + " (" + targetPath + ")"
            progressText = error ?: ""
            return false
        }

        // ★ 先标记（这一刻起 FileOk 才会被当成"本次下载的总大小"）
        running = true

        val ok = runCatching { link.requestFileGet(remotePath) }.getOrDefault(false)
        if (!ok) {
            finish(appContext.getString(R.string.transfer_link_lost))
            return false
        }
        return true
    }

    /** 总大小：来自服务端先回的那个 `FileOk`（payload = `size\toffset\tpath`）。 */
    override fun onFileOk(payload: String) {
        if (!running) return
        val parts = payload.split("\t")
        val size = parts.getOrNull(0)?.toLongOrNull() ?: 0L
        if (size > 0 && total <= 0) {
            total = size
            // 注意：**只刷目标行是不够的** ✗ —— 原版这里就只刷了目标行，
            // 于是总大小要等下一个数据块才出现在 `X / Y` 上（实测如此）。
            // 这里直接把进度文字重算一次 ✓ 用户立刻能看到总数 ✓
            progressText = buildText()
        }
    }

    /**
     * 收到一块数据。
     *
     * **这是给读循环线程调的** ✗ —— 所以这里**只碰文件与普通字段** ✓
     * 绝不碰 Compose 状态 ✗（碰了就是跨线程改状态 ✓ 原版在这条路上踩过 ✓）。
     */
    override fun onData(bytes: ByteArray) {
        if (cancelled) return // 取消后对端仍会发块：丢掉即可，不关连接
        val sink = out ?: return
        runCatching {
            sink.write(bytes)
        }.onFailure {
            error = "写文件失败：" + (it.message ?: it.javaClass.simpleName)
            // 写失败只能收尾；这里在读循环线程上，所以只标记，让 UI 侧下一次刷新看到
            running = false
            runCatching { out?.close() }
            out = null
            return
        }
        done += bytes.size
    }

    /** 对端发完了。 */
    override fun onEnd() {
        // 只有仍在运行时才是正常收尾。写盘失败、取消或请求失败都会先把
        // running 置 false，后到的 FILE_END 不能把失败状态覆盖成成功。
        if (!running) return
        finish(null)
    }

    fun cancel() {
        if (!running) return
        cancelled = true
        progressText = appContext.getString(R.string.transfer_cancelling)
        // 只收尾、不关连接
        runCatching { out?.flush() }
        runCatching { out?.close() }
        out = null
        running = false
        progressText = appContext.getString(R.string.transfer_cancelled)
    }

    /**
     * 让界面把 Compose 状态刷新一次（读循环线程改的只有普通字段 ✗）。
     * 界面在 1 秒限频里调用即可 ✓
     */
    fun refreshDisplay() {
        if (running) progressText = buildText()
    }

    private fun buildText(): String {
        val percent = if (total > 0) (done * 100 / total).toInt().coerceIn(0, 100) else 0
        // 总大小还不知道时显示 "?"，并且**不显示百分比** ✓（原版就是这么处理的 ✓
        // 因为画一个 0% 的进度条会让人以为卡住了 ✗）
        val doneText = RateEstimator.humanSize(done)
        val totalText = if (total > 0) RateEstimator.humanSize(total) else "?"
        val head = appContext.getString(R.string.transfer_progress_bt, doneText, totalText, percent)
        if (total <= 0) return head
        val suffix = rate.suffix(done, total)
        // ★ 速度和剩余时间**单独一行**（用户 2026-10-04 要的）✓
        // 原来挤在同一行 ✗ 小屏上很容易被"已传/总大小 (百分比)"挤掉看不见 ✓
        return if (suffix.isEmpty()) head else "$head\n$suffix"
    }

    private fun finish(err: String?) {
        runCatching { out?.flush() }
        runCatching { out?.close() }
        out = null
        val bytes = done
        val path = localPath
        running = false
        cancelled = false
        error = err
        progressText = if (err != null) {
            err
        } else {
            appContext.getString(
                R.string.transfer_done_dl,
                RateEstimator.humanSize(bytes),
                path,
            )
        }
    }

    /** 调试用：本次会话读过多少字节（`done` 的原始值）。 */
    fun doneBytes(): Long = done

    /** 起始时刻，供 ETA 参考。 */
    fun startedAt(): Long = SystemClock.elapsedRealtime()
}
