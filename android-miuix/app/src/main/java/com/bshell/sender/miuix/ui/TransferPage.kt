package com.bshell.sender.miuix.ui

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.OpenableColumns
import java.io.File
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.windowInsetsTopHeight
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.bshell.sender.BshNative
import com.bshell.sender.R
import com.bshell.sender.miuix.session.BluetoothDownload
import com.bshell.sender.miuix.session.BluetoothUpload
import com.bshell.sender.miuix.session.PendingTransfer
import com.bshell.sender.miuix.session.TerminalSession
import com.bshell.sender.miuix.session.TransportChoice
import com.bshell.sender.miuix.session.TransferController
import com.bshell.sender.miuix.session.TransferPhase
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.theme.MiuixTheme

/**
 * 第 ③ 栏：文件传输。
 *
 * 目录浏览器、上传、下载和复制/移动都已接通。文件操作按页面的传输通道选择分流，
 * WiFi 使用 Rust 的一次性调用，蓝牙复用当前终端会话的 RFCOMM 文件事件流。
 *
 * **两条链路读目录的分叉点**：
 * * 蓝牙连着 → 走 `link.requestFileList()`，结果**异步**回到 `onFileList`
 * * 否则有 WiFi 地址 → 走 `nativeWifiList()`，**阻塞调用**，必须丢到后台线程
 *
 * 两边返回的是**同一段文本**（第一行是实际路径，之后每行 `D|F \t 名字 \t 大小 \t 时间`），
 * 所以解析与渲染只有一套。
 */
/** 浏览器的兜底起始目录（**只在路径栏是空的、且没有上次浏览记录时**才用它）。 */
private const val DEFAULT_BROWSE_DIR = "/sdcard/Download"

/**
 * 列目录**等回复的上限**（毫秒）。
 *
 * 超过就认定这条链路已经不可用了 ✓ —— 蓝牙的半开连接是**收不到 EOF** 的 ✗：
 * 对端执行端被杀掉、走远、或者蓝牙断了之后，本端 socket 还"看着是连着的" ✗
 * 于是请求写进黑洞：**既没有回复也没有报错**，界面永远停在「正在读取目录 …」✗
 *
 * 8 秒的来历：干净会话下实测回包在**几十毫秒**内 ✓（第 81 轮连点 8 次全部即时回 ✓），
 * 所以 8 秒已经是"明显不正常"了，同时又不至于在网络慢时误报 ✓
 */
private const val BROWSE_TIMEOUT_MS = 8000L

/**
 * 决定「浏览」按钮**该从哪个目录开始**。
 *
 * ⚠️ **这一版是改过的（第 80 轮）** —— 上一版按"上级目录"猜目录，被用户指出
 * **会挡住正常访问** ✗：比如路径栏填 `/system`、`/data`、`/storage/emulated/0`
 * （真实目录、只是没写结尾的 `/`），上一版会把它当**文件**、改去它的上级或兜底目录 ✗
 * 于是这些地方根本进不去 ✓ 用户的原话：「从来不 / 可能会影响正常访问」✓
 *
 * 现在的规则**不猜**：
 *
 * 1. 路径栏**填了什么就用什么** ✓（是目录就直接进；是文件就报错 →
 *    [load] 会**自动退到它所在目录再试一次** ✓ 所以不会变成死路 ✓）
 * 2. 路径栏空着 → 回到**上次浏览过的目录** ✓（跨重启有效）
 * 3. 都没有 → [DEFAULT_BROWSE_DIR] ✓
 *
 * 「绝不 `/`」那条只约束**第 3 条的自动兜底**：自动跳根目录会让人"找不到卡"
 * （`/sdcard`、`/storage/emulated/0` 都不在根目录的列表里）✗
 * —— 但**手动**填 `/` 照样能进根目录 ✓ 「上一级」也能一路退到 `/` ✓
 */
private fun browseStart(remotePath: String, lastBrowse: String): String {
    val typed = remotePath.trim()
    if (typed.isNotEmpty()) return typed
    return lastBrowse.ifBlank { DEFAULT_BROWSE_DIR }
}

@Composable
fun TransferPage(session: TerminalSession, onOpenSettings: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    // 地址 / 端口 / token 与连接页共用同一份设置（同一个 prefs）
    var host by remember { mutableStateOf(session.loadWifiHost()) }
    var port by remember { mutableStateOf(session.loadFilePort().toString()) }
    var token by remember { mutableStateOf(session.loadToken()) }
    var remotePath by remember { mutableStateOf(session.loadRemotePath()) }
    var threads by remember { mutableStateOf(session.loadThreads()) }
    // ★ 2026-10-07（用户要求：允许用户自选传输协议）★
    //   传输通道在**这一页**就能改 ✓。状态由 TerminalSession 统一持有，
    //   与设置页即时同步，不会出现两页各自记住旧值。

    // ---- 浏览器状态 ----
    var browsing by remember { mutableStateOf(false) }
    var curPath by remember { mutableStateOf("") }
    var rows by remember { mutableStateOf<List<Entry>>(emptyList()) }
    var loading by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    // 蓝牙列目录是**异步**回来的 ✓ 报错时要知道当时点的是哪个目录 ✓
    var btPath by remember { mutableStateOf("") }
    // 列目录请求的序号（超时看门狗用它认定"这一趟还没回来" ✓ 见 load()）
    var loadSeq by remember { mutableStateOf(0) }
    // 这次读目录**失败就改读这个**（= 它的上一级）。只在"整串被当成目录试一次"时挂上 ✓
    // 用途：路径栏填的是**文件**时不会变成死路 ✓（第 80 轮）
    var retryPath by remember { mutableStateOf<String?>(null) }
    // ⚠️ `consumeBtList` 声明在 `load` **上面** ✗ —— Kotlin 的局部函数只能引用它上面出现过的名字，
    // 所以它**不能直接调用 `load`**（第 78 轮就是在同一个坑上编译失败过一次 ✓）。
    // 这里用一根"接力棒"把重试请求递给下面的 `LaunchedEffect` ✓
    var pendingRetry by remember { mutableStateOf<String?>(null) }
    // 上一级 / 重试时要用"路径栏 + 上次浏览"决定退到哪 ✓
    var lastBrowse by remember { mutableStateOf(session.loadLastBrowse()) }
    var menuFor by remember { mutableStateOf<Entry?>(null) }
    var propsFor by remember { mutableStateOf<Entry?>(null) }
    // 「复制 / 移动到…」的待确认来源 ✓（第 81 轮补：点复制不再直接拿当前目录当目标 ✗）
    var opFrom by remember { mutableStateOf<Entry?>(null) }
    var opMove by remember { mutableStateOf(false) }
    var notice by remember { mutableStateOf<String?>(null) }

    // 没有「所有文件访问」时，下载会按设计回退到应用私有目录 ✗ ——
    // 而系统文件管理器通常不让用户进那儿，于是**用户会以为没收到**（实测就是这么误判的）。
    // 所以这条提示必须出现在**下载发生的地方**，不能只放在设置页。
    var hasAllFiles by remember { mutableStateOf(hasAllFilesAccess(context)) }
    // ---- WiFi 并行传输（蓝牙那两条路下一轮）----
    val transfer = remember { TransferController(context) }

    // 蓝牙传输器提升到**页面级状态** ✗ —— 上一轮它们只是发起处的局部变量，
    // 于是进度卡片（只读 WiFi 那个 `transfer`）对蓝牙一无所知：
    // 蓝牙传完/传失败，界面**一点反馈都没有** ✓ 我只能靠翻文件系统才知道成功了 ✓
    // 用户看不到进度、也看不到失败原因，这在传大文件时是硬伤 ✗
    var btUp by remember { mutableStateOf<BluetoothUpload?>(null) }
    var btDl by remember { mutableStateOf<BluetoothDownload?>(null) }
    // ★ 传输状态提到页面顶层（用户 2026-10-04 要的：速度/进度条**钉在页面底部**）
    // 原来这几个值算在滚动区里面 ✗ → 页面一滚就看不见了 ✓ 现在底部那条一直可见 ✓
    val btUpNow = btUp?.takeIf { it.running }
    val btDlNow = btDl?.takeIf { it.running }
    val btBusy = btUpNow != null || btDlNow != null

    /**
     * 文件传输走哪条链路 —— **用户可在设置页选**（用户 2026-10-04 要的）。
     *
     * | 设置 | 行为 |
     * |---|---|
     * | **自动**（默认）| **先 WiFi，后蓝牙** ✓ 填了执行端 IP 就优先走 WiFi（快得多 ✓ 也不占终端那条 RFCOMM ✓），没填就回落会话链路（蓝牙）✓ |
     * | 只走 WiFi | 一律走 WiFi 文件通道（8899）✓ |
     * | 只走蓝牙 | 一律走会话链路（蓝牙 RFCOMM）✓ |
     *
     * 三条路都实测过 **逐字节（md5）一致** ✓（见 docs/miuix-progress.md）
     *
     * ⚠️ **必须声明在这个 composable 的最前面** ✗ —— Kotlin 局部函数只能引用上面出现过的名字 ✓
     * 它被「选文件发送」「取回文件」「浏览」「复制/移动」四处用到 ✓ 所以得排在它们全都上面 ✓
     * （第 87 轮在这儿编译失败过两次：`Unresolved reference 'transferWifiFirst'` ✓）
     */
    fun transferWifiFirst(): Boolean = when (session.xferChannel) {
        TransportChoice.WIFI_ONLY -> true
        TransportChoice.BT_ONLY -> false
        // 自动：填了 IP 就 WiFi 优先 ✓ 没填就回落蓝牙会话 ✓
        TransportChoice.AUTO -> host.isNotBlank()
    }

    /**
     * ★ 2026-10-07（用户要求：有 WiFi 走 WiFi）★
     * **现在这条设置实际会走哪条路** —— 给用户一眼看的 ✓。
     *
     * 为什么要显示它 ✗：以前底部那行写的是「连接了蓝牙就走蓝牙」✗
     * 而**实际逻辑早就改成"先 WiFi 后蓝牙"**了 ✓ ⇒ 文案与行为**矛盾** ✓
     * 用户看到那句话会以为自己在走蓝牙 ✓ 实际走的可能是 WiFi ✓
     * （这正是用户报的那条：「底下还显示着有蓝牙就走蓝牙」✓）。
     *
     * 现在改成**如实显示当前的选择与实际后果** ✓：
     * * 只走 WiFi ⇒ 说 WiFi ✓（并提示没填 IP 就传不了 ✓）
     * * 只走蓝牙 ⇒ 说蓝牙 ✓（并提示要先连上会话 ✓）
     * * 自动 ⇒ 说**自动，且按当前 IP 会走哪条** ✓ —— 这才是真正有用的信息 ✓
     */
    fun transferNowLabel(): String = when (session.xferChannel) {
        TransportChoice.WIFI_ONLY -> context.getString(R.string.miuix_xfer_now_wifi)
        TransportChoice.BT_ONLY -> context.getString(R.string.miuix_xfer_now_bt)
        TransportChoice.AUTO -> if (host.isNotBlank()) {
            context.getString(R.string.miuix_xfer_now_auto_wifi, host.trim())
        } else {
            context.getString(R.string.miuix_xfer_now_auto_bt)
        }
    }

    /** 获取蓝牙传输所需的会话链路，避免在选择了蓝牙后静默改走 WiFi。 */
    fun connectedBluetoothLinkOrReport() = session.currentLink()?.takeIf { session.connected } ?: run {
        error = context.getString(R.string.miuix_xfer_bt_unavailable)
        null
    }

    // 选文件：系统选择器给的是**临时授权**，拿到的 content:// 不能被 Rust 打开
    // （它只会开普通路径），所以先拷进 cacheDir 再传。
    val pickFile = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri ->
        if (uri != null) {
            notice = null
            scope.launch {
                val local = withContext(Dispatchers.IO) { copyToCache(context, uri) }
                if (local == null) {
                    notice = context.getString(R.string.transfer_busy)
                } else {
                    // 远端名：路径框非空就用它，否则用本地文件名。
                    // 原版这里有个坑：路径框会存盘，上次传 t64.bin 就留下，用户接着选
                    // APK 传过去还叫 t64.bin —— 文件是对的、名字是别人的。
                    // 上传时远端必须是**文件路径**：字段以 "/" 结尾说明用户填的是目录，
                    // 得拼上本地文件名；否则按原样当文件名用（原版就是这个语义）。
                    // 直接传目录会让服务端拿它当目标文件名 ✗ 传不出去（实测卡在这）。
                    val name = local.substringAfterLast('/')
                    val remote = when {
                        remotePath.isBlank() -> name
                        remotePath.endsWith("/") -> remotePath + name
                        else -> remotePath
                    }
                        // 同样按"有没有会话"分流 ✓
                        val link = if (!transferWifiFirst()) connectedBluetoothLinkOrReport() else null
                        if (!transferWifiFirst() && link != null) {
                            // 局部 val 就够：4ms 泵把 Runnable 排进了 Handler 的主线程队列 ✓
                            // 传输期间它一直被那个队列引用着 ✓ 不会被回收 ✓
                            val up = BluetoothUpload(context)
                            btUp = up
                            up.start(link, local, remote)
                        } else if (transferWifiFirst()) {
                            transfer.startWifi(
                                host = host.trim(),
                                port = port.toIntOrNull() ?: 8899,
                                token = token,
                                localPath = local,
                                remotePath = remote,
                                threads = threads,
                                upload = true,
                            )
                        }
                    }
                }
            }
        }
    // adb 通道：消费信箱。
    //
    // ⚠️ **key 必须是信箱里的值本身，不能是 `Unit`** ✗ ——
    // 用 `Unit` 时它只在页面**第一次组合**时跑一次 ✓ 而 `HorizontalPager` 会把页面
    // 留在内存里 ✗（翻页不销毁 ✓）→ 第二次 adb 触发时信填好了却**没人来取** ✗
    // 表现就是「脚本发了命令、什么都没发生」，而且看不出哪里错 ✗
    // （真机验证才暴露 —— 这是我这个分叉上第 3 次踩「通道建好了没人消费」的形态）
    LaunchedEffect(PendingTransfer.upload) {
        android.util.Log.i("BshClient", "BSH_MAIL upload=" + PendingTransfer.upload + " host=" + host + " token.len=" + token.length)
        PendingTransfer.upload?.let { (local, remote, th) ->
            PendingTransfer.upload = null
            val nm = local.substringAfterLast('/')
            // **拷不出来就不要开始** ✗ —— 之前这里是静默回退到原路径，
            // 结果是：服务端建出一个 0 字节的同名文件，界面上什么错都没有 ✗
            // 用户以为传完了（实测就是这么误判的，我查了三轮才定位到）。
            // Android 11+ 下应用读不了共享目录里别的应用的文件，这件事必须说出来。
            val staged = stageForUpload(context, local)
            if (staged == null) {
                notice = context.getString(R.string.miuix_upload_unreadable, local)
                return@LaunchedEffect
            }
            val target = when {
                remote.isBlank() -> nm
                remote.endsWith("/") -> remote + nm
                else -> remote
            }
            // adb 通道也要和界面一样分流 ✗ —— 之前这里无条件走 WiFi，
            // 结果"蓝牙连着"时用 adb 触发上传，走的却是 WiFi 那条 TCP ✓
            val linkNow = if (!transferWifiFirst()) connectedBluetoothLinkOrReport() else null
            if (!transferWifiFirst() && linkNow != null) {
                val up = BluetoothUpload(context)
                btUp = up
                up.start(linkNow, staged, target)
            } else if (transferWifiFirst()) {
                transfer.startWifi(
                    host = host.trim(),
                    port = port.toIntOrNull() ?: 8899,
                    token = token,
                    localPath = staged,
                    remotePath = target,
                    threads = th,
                    upload = true,
                )
            }
        }
    }
    LaunchedEffect(PendingTransfer.download) {
        android.util.Log.i("BshClient", "BSH_MAIL download=" + PendingTransfer.download)
        PendingTransfer.download?.let { (remote, th) ->
            PendingTransfer.download = null
            val linkNow = if (!transferWifiFirst()) connectedBluetoothLinkOrReport() else null
            if (!transferWifiFirst() && linkNow != null) {
                val dl = BluetoothDownload(context)
                btDl = dl
                session.btDownload = dl
                dl.start(linkNow, remote, downloadTarget(context, remote.substringAfterLast('/')))
            } else if (transferWifiFirst()) {
                transfer.startWifi(
                    host = host.trim(),
                    port = port.toIntOrNull() ?: 8899,
                    token = token,
                    localPath = downloadTarget(context, remote.substringAfterLast('/')),
                    remotePath = remote,
                    threads = th,
                    upload = false,
                )
            }
        }
    }

    /** 蓝牙列目录的结果（主线程调用，见 `TerminalSession.onBtList`）。
     *  **必须声明在 `load` 前面**：Kotlin 的局部函数只能引用它**上面**已经出现过的名字 ✗ */
    fun consumeBtList(text: String) {
        loading = false
        if (text.startsWith("!")) {
            // ⚠️ 打不开就**自动退到上一级再试一次** ✓ —— 这条正是被用户指出的那个场景：
            // 路径栏里填的往往是**文件**（那是"要取回哪个文件"）✗ 而文件不是目录，
            // 执行端会回 `!打不开目录 …` ✓ 上一版直接把这句话甩给用户，
            // 于是"浏览"看起来打不开、点「上一级」又因为 `curPath` 是空的而掉到 `/` ✗
            val fallback = retryPath
            retryPath = null
            if (fallback != null) {
                notice = "那不是目录，改看它所在的目录：$fallback"
                // 交给下面的 LaunchedEffect 去真正发请求（原因见 pendingRetry 的注释 ✓）
                pendingRetry = fallback
                return
            }
            error = "打不开目录 $btPath（走蓝牙会话）：" + text.removePrefix("!").trim()
            return
        }
        val parsed = parseListing(text)
        curPath = parsed.first
        rows = parsed.second
        retryPath = null
        // 记住这次真的读成功的目录 → 下次点「浏览」直接回到这里 ✓（跨重启有效 ✓）
        if (curPath.isNotBlank()) {
            session.saveLastBrowse(curPath)
            lastBrowse = curPath
        }
    }

    /**
     * 读一个目录。
     *
     * 两条路：
     *  * **有会话链路（蓝牙）** → 走那条 RFCOMM 列目录 ✓ 结果**异步**回来
     *    （协议 `FILE_LIST` / `FILE_LIST_OK`、执行端实现、文本格式都是现成的 ✓）
     *  * **纯 WiFi** → `nativeWifiList()`，**阻塞调用** → 必须丢到后台线程 ✓
     */
    fun load(path: String, retry: Boolean = true) {
        loading = true
        error = null
        notice = null
        // 每次请求发一个**序号**：超时看门狗靠它判断"我等的还是不是这一趟" ✓
        // （用户连点两次「刷新」时，前一趟的看门狗不能把后一趟判成超时 ✗）
        loadSeq += 1
        val mySeq = loadSeq
        // 「失败就退到上一级」**只挂一次** ✗ —— 否则 `/sdcard/Download` 失败会退到 `/sdcard`、
        // 再失败退到 `/` …… 屏幕自己一路往上跳，用户根本看不懂 ✓
        val p = path.trim()
        val up = parentOf(p)
        retryPath = if (retry && p.isNotEmpty() && up != p && up != p.trimEnd('/')) up else null
        // ★ 先 WiFi 后蓝牙（用户定的优先级）✓ —— 只有「只走蓝牙」时才用会话链路 ✓
        val wifiFirst = transferWifiFirst()
        if (!wifiFirst) {
            val btLink = connectedBluetoothLinkOrReport()
            if (btLink == null) {
                loading = false
                return
            }
            // 结果从会话链路推回来 → 装一次回调（重复装是幂等的 ✓）
            session.onBtList = { text -> consumeBtList(text) }
            btPath = path
            if (!btLink.requestFileList(path)) {
                loading = false
                error = "蓝牙列目录发不出去（会话可能刚断开）"
                return
            }
            // ★ **超时看门狗**（第 81 轮）：请求发出去了、回复**永远不来**时，
            // 原来界面就一直停在「正在读取目录 …」✗ 用户只能干等（我自己也被它骗过 ✓）。
            // 实测根因是**半开连接**：对端执行端被杀掉/走远之后，本端的蓝牙 socket
            // **收不到 EOF** ✗ → `connected` 还是 true → 请求写进黑洞，既没有回复也没有报错 ✗
            // （第 81 轮复现记录：干净会话下连点 8 次 = 8 次都回 ✓；
            //   而强停过执行端之后就一直不回 ✓）
            // 所以：**等不到就明说，并告诉用户怎么恢复** ✓ 别再让界面装死 ✓
            scope.launch {
                delay(BROWSE_TIMEOUT_MS)
                if (loadSeq == mySeq && loading) {
                    loading = false
                    error = "对端 ${BROWSE_TIMEOUT_MS / 1000} 秒没回话：这条蓝牙会话很可能已经断了" +
                        "（半开连接 —— 对端被杀掉或走远时，本端收不到断开信号）。" +
                        "去「连接」页点「断开」，再连一次就好。"
                    session.note("蓝牙会话 ${BROWSE_TIMEOUT_MS / 1000} 秒无响应，可能已断开：请断开重连")
                }
            }
            return
        }
        scope.launch {
            // WiFi 这条是**阻塞调用**（native 里自己 connect+握手）✗ 卡住就不会返回 ✗
            // 所以套一层超时：宁可报"那边没响应"，也不要界面一直转 ✓
            val wifiTimeout = BROWSE_TIMEOUT_MS * 2
            val text = withTimeoutOrNull(wifiTimeout) {
                withContext(Dispatchers.IO) {
                    runCatching {
                        BshNative.nativeWifiList(host.trim(), port.toIntOrNull() ?: 8899, token, path)
                    }.getOrElse { "ERROR\t${it.message ?: it.javaClass.simpleName}" }
                }
            }
            if (text == null) {
                loading = false
                error = "WiFi ${wifiTimeout / 1000} 秒没回话：${host.trim()}:" +
                    "${port.toIntOrNull() ?: 8899} 那边没响应（端口没开？IP 变了？）。"
                return@launch
            }
            loading = false
            if (text.startsWith("ERROR\t")) {
                // 和蓝牙那条路一样：整串当目录打不开就**退到上一级再试一次** ✓
                val fallback = retryPath
                retryPath = null
                if (fallback != null) {
                    notice = "那不是目录，改看它所在的目录：$fallback"
                    load(fallback, retry = false)
                    return@launch
                }
                // **把上下文写进报错** ✗ —— 原来只显示服务端那句话，
                // 看不出"哪个路径、走的哪条通道" ✓ 而这两件事恰恰是排查的入口 ✓
                // （纯蓝牙会话下浏览会自动改走会话链路 ✓ 到不了这里）
                val chan = "WiFi " + host.trim() + ":" + (port.toIntOrNull() ?: 8899)
                val why = text.removePrefix("ERROR\t").trim()
                error = "打不开目录 $path（走 $chan）：$why"
                return@launch
            }
            val parsed = parseListing(text)
            curPath = parsed.first
            rows = parsed.second
            retryPath = null
            if (curPath.isNotBlank()) {
                session.saveLastBrowse(curPath)
                lastBrowse = curPath
            }
        }
    }

    // 「打不开就退到上一级」的接力棒（`consumeBtList` 不能直接调用 `load`，见 pendingRetry 注释 ✓）
    LaunchedEffect(pendingRetry) {
        val target = pendingRetry
        if (target != null) {
            pendingRetry = null
            load(target, retry = false)
        }
    }

    /** 就地复制 / 移动。**不下载再上传** —— 服务端本地搬，几十 GB 的东西也是瞬时。 */
    fun copyMove(entry: Entry, target: String, move: Boolean) {
        notice = null
        // ⚠️ 双保险：**同目录直接不做** ✗✗（界面那边已经拦过一次 ✓）
        // 理由见 BrowserScreen 的 `opName` 注释：`fs::copy(src, src)` 有把源文件写坏的风险 ✓
        if (parentOf(entry.fullPath).trimEnd('/') == target.trimEnd('/')) {
            error = "目标就是它现在所在的目录，已拦下（同目录复制会把文件写坏 ✓）"
            return
        }
        // ★ 蓝牙会话在就连蓝牙（第 81 轮补）✓
        // 原来这里**只有 WiFi** ✗ —— 而用户平时就是「只走蓝牙」✓
        // 于是长按复制/移动会去连一个没在跑的 TCP 端口 ✗（阻塞调用还得干等 ✗）
        // 协议里本来就有 FILE_COPY → FILE_OK ✓ 执行端也早实现好了 ✓ 只是一直没接上 ✗
        if (!transferWifiFirst()) {
            val btLink = connectedBluetoothLinkOrReport()
            if (btLink == null) return
            session.onBtCopy = { payload ->
                if (payload.startsWith("!")) {
                    error = (if (move) "移动失败：" else "复制失败：") +
                        payload.removePrefix("!").trim()
                } else {
                    error = null
                    notice = context.getString(if (move) R.string.entry_move else R.string.entry_copy) +
                        " → " + payload.trim()
                }
                // 操作完**只刷新**，不重开浏览器：用户还停在原来的目录里 ✓
                load(curPath.ifEmpty { remotePath })
                menuFor = null
            }
            session.copyPending = true
            if (!btLink.requestFileCopy(entry.fullPath, target, move)) {
                session.copyPending = false
                error = "蓝牙复制 / 移动发不出去（会话可能刚断开）"
            }
            return
        }
        scope.launch {
            val result = withContext(Dispatchers.IO) {
                runCatching {
                    BshNative.nativeWifiCopy(
                        host.trim(), port.toIntOrNull() ?: 8899, token,
                        entry.fullPath, target, move,
                    )
                }.getOrElse { "ERROR\t${it.message ?: it.javaClass.simpleName}" }
            }
            notice = if (result.startsWith("ERROR\t")) {
                result.removePrefix("ERROR\t")
            } else {
                context.getString(if (move) R.string.entry_move else R.string.entry_copy) +
                    " → " + target
            }
            // 操作完**只刷新**，不重开浏览器：用户还停在原来的目录里
            load(curPath.ifEmpty { remotePath })
            menuFor = null
        }
    }

    // ---- 浏览器打开时整页让位给它（不做弹窗：弹窗在 Compose 里更容易出层次问题）----
    if (browsing) {
        // 入场动画只包在外面这一层 ✓ —— if + return 骨架、读写的状态一个字没动 ✓
        BrowserEntry {
            BrowserScreen(
                title = curPath.ifEmpty { remotePath },
                rows = rows,
                loading = loading,
                error = error,
                notice = notice,
                menuFor = menuFor,
                propsFor = propsFor,
                onClose = { browsing = false; menuFor = null; propsFor = null },
                onRefresh = {
                    load(curPath.ifEmpty { browseStart(remotePath, session.loadLastBrowse()) })
                },
                // ⚠️ **`curPath` 是空的就别退** ✗ —— 老代码 `parentOf("")` 返回 `/`，
                // 于是"打不开的目录"点一下「上一级」会直接掉到根目录（用户报的就是这个 ✓）
                onUp = {
                    if (curPath.isNotBlank()) {
                        load(parentOf(curPath))
                    } else {
                        load(browseStart(remotePath, session.loadLastBrowse()))
                    }
                },
                onEnter = { entry -> if (entry.isDir) load(entry.fullPath) else remotePath = entry.fullPath },
                onMenu = { entry -> menuFor = if (menuFor?.fullPath == entry.fullPath) null else entry },
                onProps = { entry -> propsFor = entry },
                onCopy = { entry -> opFrom = entry; opMove = false; menuFor = null },
                onMove = { entry -> opFrom = entry; opMove = true; menuFor = null },
                // 浏览器里的「下载」把文件路径填入传输页，真正的传输统一走「取回文件」
                // 那条路，进度、速率、取消和通道选择都复用同一套实现。
                onPickForDownload = { entry ->
                    remotePath = entry.fullPath
                    session.saveRemotePath(entry.fullPath)
                    notice = "已填进「取回哪个文件」：关掉浏览器后点「取回文件」就开始下载"
                    menuFor = null
                },
                opName = opFrom?.name,
                opMove = opMove,
                onOpConfirm = {
                    val src = opFrom
                    if (src != null) {
                        val dest = curPath.ifBlank { remotePath }
                        // ⚠️ **同目录必须拦下** ✗✗ —— 复制到自己身上不是"没效果"，
                        // 而是 `fs::copy(src, src)`：源文件有被截成 0 字节的风险 ✗（真丢数据 ✓）
                        if (parentOf(src.fullPath).trimEnd('/') == dest.trimEnd('/')) {
                            error = "目标就是它现在所在的目录 ✗ —— 先在列表里进到别的目录，" +
                                "再点「就" + (if (opMove) "移动" else "复制") + "到这里」。" +
                                "（同目录复制会把文件写坏，所以这里直接拦下 ✓）"
                            opFrom = null
                        } else {
                            copyMove(src, dest, opMove)
                            opFrom = null
                        }
                    }
                },
                onOpCancel = { opFrom = null },
            )
        }
        return
    }

    Column(Modifier.fillMaxSize()) {
        Spacer(Modifier.windowInsetsTopHeight(WindowInsets.statusBars))

        Column(
            Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 12.dp),
        ) {
            // ★ 2026-10-07（用户要求：有 WiFi 走 WiFi，且允许用户自选传输协议）★
            //   把「传输通道」选择器**放在传输页本身** ✗ 原来只在设置页有 ✓
            //   用户的原话是"在文件传输中…允许用户自选传输协议" ✓
            //   要传东西的人不该为了改一条线路先跑去设置页 ✓。
            //   与设置页那组**共用同一份状态**（`session.loadXferChannel` /
            //   `saveXferChannel` ✓）⇒ 两边永远一致 ✓ 不存在两套配置打架 ✓。
            SectionTitle(stringResource(R.string.miuix_xfer_channel))
            Card {
                // 当前**实际**会走哪条 —— 这是用户最需要一眼看到的事 ✓
                InfoRow(
                    label = stringResource(R.string.miuix_xfer_now),
                    value = transferNowLabel(),
                )
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    listOf(
                        TransportChoice.AUTO to stringResource(R.string.miuix_xfer_auto),
                        TransportChoice.WIFI_ONLY to stringResource(R.string.miuix_xfer_wifi),
                        TransportChoice.BT_ONLY to stringResource(R.string.miuix_xfer_bt),
                    ).forEach { (choice, label) ->
                        Box(
                            Modifier
                                .weight(1f)
                                .height(36.dp)
                                .background(
                                    if (choice == session.xferChannel) {
                                        MiuixTheme.colorScheme.primary
                                    } else {
                                        Color(0x14808080)
                                    },
                                    RoundedCornerShape(9.dp),
                                )
                                .clickable {
                                    session.saveXferChannel(choice)
                                },
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                label,
                                style = MiuixTheme.textStyles.footnote2,
                                color = if (choice == session.xferChannel) {
                                    Color.White
                                } else {
                                    MiuixTheme.colorScheme.onSurface
                                },
                            )
                        }
                    }
                }
                Text(
                    text = stringResource(R.string.miuix_xfer_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }

            // ---- 对端 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_target))
            Card {
                if (session.connected) {
                    InfoRow(stringResource(R.string.transfer_title), session.linkLabel)
                }
                LabeledField(stringResource(R.string.miuix_host_hint), host, {
                    host = it
                    session.saveWifiHost(it)
                }, "192.168.1.10")
                LabeledField(stringResource(R.string.miuix_port_hint), port, {
                    port = it
                    session.saveFilePort(it.toIntOrNull() ?: 8899)
                }, "8899")
                // token 也要能在这里填：文件传输走的是**独立于终端会话**的 TCP 通道，
                // 用户很可能一进来就想直接传文件，没去连接页填过。
                LabeledField(stringResource(R.string.miuix_token_hint), token, {
                    token = it
                    session.saveToken(it)
                }, stringResource(R.string.miuix_token_placeholder))
            }


            // ---- 路径与线程 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_path))
            Card {
                LabeledField(
                    stringResource(R.string.remote_path_hint), remotePath,
                    { remotePath = it; session.saveRemotePath(it) }, "/sdcard/Download",
                )
                // 线程数是**上限**不是硬性条数：每条连接都要一次 TCP 握手加一次往返，
                // 分到的数据还没握手开销大就纯亏（实测 4 MB 拆 64 条比 1 条慢三倍）。
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        stringResource(R.string.threads_label),
                        style = MiuixTheme.textStyles.footnote2,
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    )
                    Spacer(Modifier.width(8.dp))
                    listOf(1, 2, 4, 8, 16, 32).forEach { n ->
                        Box(
                            Modifier
                                .weight(1f)
                                .height(34.dp)
                                .background(
                                    if (n == threads) MiuixTheme.colorScheme.primary else Color(0x14808080),
                                    RoundedCornerShape(8.dp),
                                )
                                .clickable {
                                    threads = n
                                    session.saveThreads(n)
                                },
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                "$n",
                                style = MiuixTheme.textStyles.footnote2,
                                color = if (n == threads) Color.White else MiuixTheme.colorScheme.onSurface,
                            )
                        }
                    }
                }
            }

            // ---- 动作 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_actions))
            Card {
                ActionRow(stringResource(R.string.send_file), "", enabled = true) {
                    pickFile.launch(arrayOf("*/*"))
                }
                    // 落点提示紧贴「取回文件」：放屏幕外等于没放 ✗
                    if (!hasAllFiles) {
                        Text(
                            text = stringResource(R.string.miuix_dl_fallback),
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                            style = MiuixTheme.textStyles.footnote2,
                            color = Color(0xFFD9534F),
                        )
                        Row(
                            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
                            horizontalArrangement = Arrangement.End,
                        ) {
                            SmallButton(stringResource(R.string.miuix_storage_request)) {
                                onOpenSettings()
                                hasAllFiles = hasAllFilesAccess(context)
                            }
                        }
                    }
                ActionRow(stringResource(R.string.get_file), "", enabled = true) {
                    if (remotePath.isBlank()) {
                        notice = context.getString(R.string.device_manual_need_ip)
                    } else {
                        // 路由由页面上的传输通道选择决定：蓝牙模式必须复用会话那条 RFCOMM，
                        // WiFi 模式才会另开 TCP。没有蓝牙会话时不再静默换路由。
                        val link = if (!transferWifiFirst()) connectedBluetoothLinkOrReport() else null
                        if (!transferWifiFirst() && link != null) {
                            val local = downloadTarget(context, remotePath.substringAfterLast('/'))
                            // ⚠️ **先把它挂上再 start** ✗ —— 服务端先回的那个带总大小的
                            // `FileOk` 会被转发到 `btDownload` ✓ 挂晚了那条消息就没人接 ✗
                            // 界面会永远显示 `?`、也算不出 ETA（原版旧 bug：一直显示 "352 KB / ?" ✓）
                            val dl = BluetoothDownload(context)
                            btDl = dl
                            session.btDownload = dl
                            notice = null
                            dl.start(link, remotePath, local)
                        } else if (transferWifiFirst()) {
                            val local = downloadTarget(context, remotePath.substringAfterLast('/'))
                            transfer.startWifi(
                                host = host.trim(),
                                port = port.toIntOrNull() ?: 8899,
                                token = token,
                                localPath = local,
                                remotePath = remotePath,
                                threads = threads,
                                upload = false,
                            )
                        }
                }
                }  // 补：ActionRow lambda 的收尾（分支多了一层 if/else）
                ActionRow(
                    stringResource(R.string.browse_button),
                    stringResource(R.string.browse_title),
                    enabled = true,
                ) {
                    browsing = true
                    // 已经在浏览某个目录 → 就停在原处 ✓（关了再开不跳走 ✓）
                    // 否则：路径栏填了什么就用什么 ✓（是文件也没关系，load 会自动退到它的目录 ✓）
                    // 路径栏空着 → 回到上次浏览的目录 ✓，都没有才用兜底目录 ✓
                    load(curPath.ifEmpty { browseStart(remotePath, session.loadLastBrowse()) })
                }
            }

            // ---- 传输进度：**已挪到页面底部那条固定栏**（用户 2026-10-04 指定位置）----
            // 原来这张卡在滚动区里 ✗ 页面一滚（或内容一长）就看不见了 ✓
            // 现在统一由下面 `TransferBar` 渲染 ✓ 这里只留错误文字 ✓
            (transfer.error ?: btUp?.error ?: btDl?.error)?.let { err ->
                Text(
                    err,
                    Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = Color(0xFFD9534F),
                )
            }

            Spacer(Modifier.height(16.dp))
            // ★ 2026-10-07（用户要求：有 WiFi 走 WiFi）★
            //   这里原来是 `miuix_phase3_note` ✓ 文案是「连接了蓝牙就走蓝牙」✗
            //   —— **与实际行为矛盾** ✓ 实际早就是"先 WiFi 后蓝牙"了 ✓
            //   用户正是看着这行字报的这个问题 ✓。
            //   现在换成**如实**的一句：先说默认优先 WiFi ✓
            //   再说当前这条设置实际走哪条 ✓（`transferNowLabel()` ✓）。
            Text(
                stringResource(R.string.miuix_xfer_footer, transferNowLabel()),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
            Spacer(Modifier.height(16.dp))
        }

        // ★★★ 传输条：**钉在页面底部**（用户 2026-10-04 在截图上圈的位置）★★★
        // 不随页面滚动 ✓ 条一出现就带：进度条 / 已传·总大小·百分比 / **速率 · 剩余时间** / 取消 ✓
        // 空闲时不占地方（`if` 一关就没了 ✓）
        if (transfer.phase != TransferPhase.IDLE || btBusy) {
            TransferBar(
                done = when {
                    btUpNow != null -> btUpNow.done
                    btDlNow != null -> btDlNow.done
                    else -> transfer.done
                },
                total = when {
                    btUpNow != null -> btUpNow.total
                    btDlNow != null -> btDlNow.total
                    else -> transfer.total
                },
                text = when {
                    btUpNow != null -> btUpNow.progressText
                    btDlNow != null -> btDlNow.progressText
                    else -> transfer.progressText
                },
                onCancel = {
                    // 谁在跑就取消谁（蓝牙取消不能关连接 ✗）
                    when {
                        btUpNow != null -> btUpNow.cancel()
                        btDlNow != null -> btDlNow.cancel()
                        else -> transfer.cancel()
                    }
                },
            )
        }
    }
}

/**
 * 底部传输条（用户 2026-10-04 指定位置）。
 *
 * 两行文字：第一行「已传 / 总大小 (百分比) · 线程」✓ 第二行「**速率 · 剩余时间**」✓
 * （第二行由 `RateEstimator` 产出 ✓ 三条路共用 ✓ 且 0.25 秒就出第一个粗估 ✓）
 */
@Composable
private fun TransferBar(done: Long, total: Long, text: String, onCancel: () -> Unit) {
    val permille = if (total > 0) (done * 1000 / total).toInt().coerceIn(0, 1000) else 0
    // ★ 进度条补上插值：原来直接拿原始比例填宽度，数字一跳条就跟着一跳 ✗
    //   目标值算法与原来逐位一致（还是上面那个 permille ✓），只是显示时用
    //   animateFloatAsState 按 Motion.standard 档平滑追上去 ✓
    //   —— 只读进度、不写任何状态 ✓，取消 / 分片那套逻辑一个字没动 ✓
    val fraction by animateFloatAsState(
        targetValue = permille / 1000f,
        animationSpec = standardTween(),
        label = "transferBarProgress",
    )
    Column(
        Modifier
            .fillMaxWidth()
            .background(MiuixTheme.colorScheme.surfaceContainer)
            .padding(top = 8.dp),
    ) {
        Box(
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp)
                .height(6.dp)
                .background(Color(0x22808080), RoundedCornerShape(3.dp)),
        ) {
            Box(
                Modifier
                    .fillMaxWidth(fraction)
                    .height(6.dp)
                    .background(MiuixTheme.colorScheme.primary, RoundedCornerShape(3.dp)),
            )
        }
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = text.ifBlank { stringResource(R.string.transfer_running) },
                modifier = Modifier.weight(1f),
                style = MiuixTheme.textStyles.footnote1,
                lineHeight = 22.sp,
                maxLines = 2,
                color = MiuixTheme.colorScheme.onSurface,
            )
            SmallButton(stringResource(R.string.transfer_cancel), onCancel)
        }
        Spacer(Modifier.height(4.dp))
    }
}

// ---------------------------------------------------------------------------
// 浏览器的入场动画（只进不出 ✓）
// ---------------------------------------------------------------------------

/**
 * 给文件浏览器套一层「淡入 + 上滑」的入场：alpha 0 到 1、从下方 24dp 滑到位，
 * 时长取 Motion 的 standard 档（250 毫秒，FastOutSlowInEasing ✓）。
 *
 * 为什么只有入场：关浏览器时它必须立刻消失（零退出动画）✓ ——
 * 所以刻意不用 AnimatedVisibility（那会带出退出动画，把关的动作拖慢 ✗），
 * 也不去动 if (browsing) { ...; return } 那个骨架 ✓。
 *
 * 动画只读自己的进度值画层属性（alpha / translationY）✓
 * —— 不改布局、不碰 browsing 等任何业务状态 ✓。
 */
@Composable
private fun BrowserEntry(content: @Composable () -> Unit) {
    // 每次进组合都从 0 重新起 ⇒ 打开一次就播一次入场 ✓
    val progress = remember { Animatable(0f) }
    LaunchedEffect(Unit) {
        progress.animateTo(1f, standardTween())
    }
    // 进度值在 graphicsLayer 的 lambda 里读 ✓（2026-10-07 审计的 perf 建议）：
    // 这个 lambda 每帧执行、读到的快照 state 只让**这一层**失效重绘 ✗
    // 不会让 Box 与 content() 整棵子树跟着重组 ✓ —— 浏览器列表节点多，
    // 若在组合期读，入场 250 毫秒内会每帧重组整棵子树（低端机可能卡一下）✓。
    // 层属性只改 alpha 与位移，不改尺寸、不碰 browsing 等任何业务状态 ✓
    Box(
        Modifier.graphicsLayer {
            val t = progress.value
            alpha = t
            translationY = (1f - t) * 24.dp.toPx()
        },
    ) {
        content()
    }
}

// ---------------------------------------------------------------------------
// 浏览器
// ---------------------------------------------------------------------------

@Composable
private fun BrowserScreen(
    title: String,
    rows: List<Entry>,
    loading: Boolean,
    error: String?,
    notice: String?,
    menuFor: Entry?,
    propsFor: Entry?,
    onClose: () -> Unit,
    onRefresh: () -> Unit,
    onUp: () -> Unit,
    onEnter: (Entry) -> Unit,
    onMenu: (Entry) -> Unit,
    onProps: (Entry) -> Unit,
    onCopy: (Entry) -> Unit,
    onMove: (Entry) -> Unit,
    onPickForDownload: (Entry) -> Unit,
    // ★ 「把某项复制/移动到**哪个**目录」的待确认状态（第 81 轮补）✓
    // 老做法是点「复制」直接以**当前目录**为目标 ✗ —— 而条目本来就在当前目录里 ✗
    // 于是服务端收到"把 A 复制成 A"：Linux 上 `fs::copy` 同路径**可能把源文件截成 0 字节** ✗✗
    // 现在改成两步：点复制 → 先在列表里走到目标目录 → 点「就这里」✓（同目录会被拦下 ✓）
    opName: String?,
    opMove: Boolean,
    onOpConfirm: () -> Unit,
    onOpCancel: () -> Unit,
) {
    Column(Modifier.fillMaxSize()) {
        SmallTopAppBar(
            title = title,
            actions = {
                Text(
                    stringResource(R.string.browse_close),
                    modifier = Modifier.clickable(onClick = onClose).padding(horizontal = 12.dp),
                    style = MiuixTheme.textStyles.button,
                )
            },
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            SmallButton(stringResource(R.string.browse_up), onUp)
            SmallButton(stringResource(R.string.browse_refresh), onRefresh)
        }

        // ---- 复制 / 移动的确认条 ----
        if (opName != null) {
            Text(
                text = "把「$opName」" + (if (opMove) "移动" else "复制") + "到：" + title,
                Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                style = MiuixTheme.textStyles.footnote1,
                color = MiuixTheme.colorScheme.onSurface,
            )
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 2.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                SmallButton(if (opMove) "就移动到这里" else "就复制到这里", onOpConfirm)
                SmallButton(stringResource(R.string.miuix_cancel), onOpCancel)
            }
        }

        if (notice != null) {
            Text(
                notice,
                Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.primary,
            )
        }

        Column(Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState())) {
            when {
                loading -> Text(
                    stringResource(R.string.browse_loading),
                    Modifier.padding(12.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                error != null -> Text(
                    error,
                    Modifier.padding(12.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = Color(0xFFD9534F),
                    // **限行 + 省略** ✗：这一步是必须的，因为服务端的报错可能很长 ——
                    // 实测它会把"每个试过的路径各报一遍"整段返回（用户截图里那 4 行重复
                    // 就是这么来的 ✗），不限行的话能把整页撑爆、把按钮挤出屏幕 ✓
                    // 界面只负责"告诉用户失败了 + 为什么的第一行" ✓ 细节看日志 ✓
                    maxLines = 4,
                    overflow = TextOverflow.Ellipsis,
                )
                rows.isEmpty() -> Text(
                    stringResource(R.string.browse_empty),
                    Modifier.padding(12.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                else -> rows.forEach { entry ->
                    EntryRow(entry, menuFor?.fullPath == entry.fullPath, onEnter, onMenu)
                    if (menuFor?.fullPath == entry.fullPath) {
                        Row(
                            Modifier.fillMaxWidth().padding(start = 12.dp, bottom = 6.dp),
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            SmallButton(stringResource(R.string.entry_download)) { onPickForDownload(entry) }
                            SmallButton(stringResource(R.string.entry_copy)) { onCopy(entry) }
                            SmallButton(stringResource(R.string.entry_move)) { onMove(entry) }
                            SmallButton(stringResource(R.string.entry_props)) { onProps(entry) }
                        }
                    }
                }
            }
        }
    }

    // ---- 属性：数据全部来自列表行本身，不再发一次请求 ----
    propsFor?.let { entry ->
        Column(
            Modifier
                .fillMaxSize()
                .background(Color(0xCC000000))
                .clickable { onProps(entry).let { } },
            verticalArrangement = Arrangement.Center,
        ) {
            Column(
                Modifier
                    .fillMaxWidth()
                    .padding(24.dp)
                    .background(MiuixTheme.colorScheme.surface, RoundedCornerShape(14.dp))
                    .padding(16.dp),
            ) {
                PropRow(stringResource(R.string.prop_name), entry.name)
                PropRow(stringResource(R.string.prop_path), entry.fullPath)
                PropRow(
                    stringResource(R.string.prop_type),
                    stringResource(if (entry.isDir) R.string.prop_type_dir else R.string.prop_type_file),
                )
                PropRow(
                    stringResource(R.string.prop_size),
                    if (entry.isDir) "—" else "${entry.size} (${entry.size} B)",
                )
                PropRow(stringResource(R.string.prop_mtime), entry.time.ifBlank { stringResource(R.string.prop_unknown) })
                Spacer(Modifier.height(10.dp))
                SmallButton(stringResource(R.string.browse_close)) { onProps(entry) }
            }
        }
    }
}

@Composable
private fun EntryRow(entry: Entry, expanded: Boolean, onEnter: (Entry) -> Unit, onMenu: (Entry) -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .background(if (expanded) Color(0x14808080) else Color.Transparent)
            .clickable { onEnter(entry) }
            .padding(horizontal = 12.dp, vertical = 9.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = if (entry.isDir) "📁" else "📄",
            style = MiuixTheme.textStyles.footnote1,
        )
        Spacer(Modifier.width(8.dp))
        Column(Modifier.weight(1f)) {
            Text(entry.name, style = MiuixTheme.textStyles.body2, color = MiuixTheme.colorScheme.onSurface)
            Text(
                text = if (entry.isDir) entry.time else "${humanSize(entry.size)} · ${entry.time}",
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
        }
        Text(
            text = "⋮",
            modifier = Modifier
                .clickable { onMenu(entry) }
                .padding(horizontal = 10.dp, vertical = 4.dp),
            style = MiuixTheme.textStyles.body2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
    }
}

// ---------------------------------------------------------------------------
// 解析：第一行是实际路径，之后每行 `D|F \t 名字 \t 大小 \t 时间`
// ---------------------------------------------------------------------------

/** 一个目录项。 */
data class Entry(
    val isDir: Boolean,
    val name: String,
    val size: Long,
    val time: String,
    val parent: String,
) {
    val fullPath: String get() = if (parent.endsWith("/")) "$parent$name" else "$parent/$name"
}

/**
 * 解析列表文本。
 *
 * **用拆 tab 的方式解析，不按固定宽度**：名字里可以有空格，大小与时间可能为空
 * （目录就没有大小），任何按列宽取字段的写法都会错位（原版注释里专门记了这条）。
 */
internal fun parseListing(text: String): Pair<String, List<Entry>> {
    val lines = text.split("\n").filter { it.isNotBlank() }
    if (lines.isEmpty()) return "" to emptyList()
    val path = lines.first().trim()
    val rows = lines.drop(1).mapNotNull { line ->
        val parts = line.split("\t")
        if (parts.size < 2) return@mapNotNull null
        val kind = parts[0].trim()
        Entry(
            isDir = kind == "D",
            name = parts[1],
            size = parts.getOrNull(2)?.trim()?.toLongOrNull() ?: 0L,
            time = parts.getOrNull(3)?.trim() ?: "",
            parent = path,
        )
    }
    return path to rows
}

/** 上一级。根目录时原地不动。 */
internal fun parentOf(path: String): String {
    val p = path.trimEnd('/')
    if (p.isEmpty()) return "/"
    val at = p.lastIndexOf('/')
    return if (at <= 0) "/" else p.substring(0, at)
}

internal fun humanSize(bytes: Long): String = when {
    bytes >= 1024L * 1024 * 1024 -> "%.1f GB".format(bytes / 1024.0 / 1024 / 1024)
    bytes >= 1024L * 1024 -> "%.1f MB".format(bytes / 1024.0 / 1024)
    bytes >= 1024L -> "%.1f KB".format(bytes / 1024.0)
    else -> "$bytes B"
}

// ---------------------------------------------------------------------------
// 小部件
// ---------------------------------------------------------------------------

@Composable
private fun SectionTitle(title: String) {
    Text(
        text = title,
        modifier = Modifier.padding(start = 4.dp, top = 12.dp, bottom = 6.dp),
        style = MiuixTheme.textStyles.footnote1,
        color = MiuixTheme.colorScheme.primary,
    )
}

@Composable
private fun Card(content: @Composable () -> Unit) {
    Column(
        Modifier
            .fillMaxWidth()
            .background(MiuixTheme.colorScheme.surfaceContainer, RoundedCornerShape(16.dp))
            .padding(vertical = 6.dp),
    ) { content() }
}

@Composable
private fun InfoRow(label: String, value: String) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            Modifier.weight(1f),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Text(value.ifBlank { "—" }, style = MiuixTheme.textStyles.footnote2, color = MiuixTheme.colorScheme.onSurface)
    }
}

@Composable
private fun LabeledField(label: String, value: String, onValueChange: (String) -> Unit, hint: String) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp)) {
        Text(
            label,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Spacer(Modifier.height(4.dp))
        Box(
            Modifier
                .fillMaxWidth()
                .height(38.dp)
                .background(Color(0x14808080), RoundedCornerShape(8.dp))
                .padding(horizontal = 8.dp),
            contentAlignment = Alignment.CenterStart,
        ) {
            if (value.isEmpty()) {
                Text(hint, style = MiuixTheme.textStyles.footnote2, color = Color(0xFF909090))
            }
            BasicTextField(
                value = value,
                onValueChange = onValueChange,
                singleLine = true,
                textStyle = TextStyle(fontSize = 14.sp, color = MiuixTheme.colorScheme.onSurface),
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

@Composable
private fun ActionRow(label: String, note: String, enabled: Boolean = false, onClick: () -> Unit = {}) {
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            Modifier.weight(1f),
            style = MiuixTheme.textStyles.body2,
            color = if (enabled) MiuixTheme.colorScheme.primary else MiuixTheme.colorScheme.onSurface,
        )
        Text(
            if (enabled) "›" else note,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
    }
}

@Composable
private fun SmallButton(label: String, onClick: () -> Unit) {
    Box(
        Modifier
            .height(38.dp)
            .background(
                MiuixTheme.colorScheme.primary.copy(alpha = 0.12f),
                RoundedCornerShape(10.dp),
            )
            .clickable(onClick = onClick)
            .padding(horizontal = 14.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(label, style = MiuixTheme.textStyles.footnote2, color = MiuixTheme.colorScheme.primary)
    }
}

@Composable
private fun PropRow(label: String, value: String) {
    Row(Modifier.fillMaxWidth().padding(vertical = 5.dp)) {
        Text(
            label,
            Modifier.width(72.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Text(
            value,
            Modifier.weight(1f),
            style = TextStyle(fontSize = 13.sp, fontFamily = FontFamily.Monospace, color = MiuixTheme.colorScheme.onSurface),
        )
    }
}
// ---------------------------------------------------------------------------
// 落点与缓存
// ---------------------------------------------------------------------------

/**
 * 下载落到哪。
 *
 * 三级优先（原版顺序，理由也照抄）：
 *   1. **手填目录** —— 建不了就**继续往下走**，不是失败（用户至少还能拿到文件）
 *   2. **公共下载目录** `/sdcard/Download/BluetoothShell` —— 要有权限；
 *      文件管理器直接可见，卸载 App 也不会连文件一起删
 *   3. **应用外部私有目录** —— 深，但至少 USB / 文件管理器能找到
 *
 * **不用 cache** ✗：系统随时清，用户根本找不到。
 */
internal fun downloadTarget(context: Context, name: String): String {
    val safe = name.ifBlank { "download.bin" }
    val public = File("/sdcard/Download/BluetoothShell")
    val permitted = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)
    } else {
        context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) ==
            PackageManager.PERMISSION_GRANTED
    }
    if (permitted && (public.exists() || public.mkdirs())) return File(public, safe).absolutePath
    val external = context.getExternalFilesDir(null) ?: context.filesDir
    if (!external.exists()) external.mkdirs()
    return File(external, safe).absolutePath
}

/**
 * 把选择器给的 `content://` 拷进 cacheDir，返回普通路径。
 *
 * Rust 只会开普通文件路径，`content://` 它打不开 —— 原版也是这么绕的。
 */
internal fun copyToCache(context: Context, uri: Uri): String? = runCatching {
    val name = context.contentResolver.query(uri, null, null, null, null)?.use { c ->
        val idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
        if (idx >= 0 && c.moveToFirst()) c.getString(idx) else null
    } ?: "upload.bin"
    val dst = File(context.cacheDir, name)
    context.contentResolver.openInputStream(uri)?.use { input ->
        dst.outputStream().use { output -> input.copyTo(output) }
    } ?: return null
    dst.absolutePath
}.getOrNull()

/**
 * 把要上传的文件**先拷进 cacheDir**，返回缓存里的路径。
 *
 * 两件事一起解决，缺一不可：
 *
 * 1. **权限**：Android 11+ 的作用域存储下，应用读不了别的应用放在共享目录里的文件 ✗
 *    （实测：直接上传 `/sdcard/Download/.../x.zip` 时，服务端那边会建出一个 **0 字节**的
 *    同名文件 —— 协议前半段通了、数据一个字节没写进去 ✓ 这个"0 字节"就是权限问题的指纹 ✓）。
 *    拷进自己的 cacheDir 之后就彻底属于自己了 ✓
 * 2. **`content://`**：Rust 只会开普通文件路径 ✗ 所以必须落成真实文件 ✓
 *
 * 系统选择器那条路（`copyToCache(uri)`）本来就做了这件事 ✓ —— 这个函数是为
 * **adb 通道**补的，让两条路等价 ✓ 否则「用 adb 传共享文件」永远 0 字节 ✗
 */
internal fun stageForUpload(context: Context, path: String): String? = runCatching {
    val src = File(path)
    if (!src.isFile) return null
    val dst = File(context.cacheDir, src.name)
    if (dst.exists() && dst.length() == src.length()) return dst.absolutePath
    // 拷不动时下面的 copyTo 会抛异常 → 外层 getOrNull() 得到 null ✓
    src.inputStream().use { input -> dst.outputStream().use { output -> input.copyTo(output) } }
    dst.absolutePath
}.getOrNull()
