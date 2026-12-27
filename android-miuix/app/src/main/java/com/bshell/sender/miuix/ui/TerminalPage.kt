package com.bshell.sender.miuix.ui

import android.view.ViewGroup
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.animation.core.Animatable
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import com.bshell.sender.R
import com.bshell.sender.miuix.term.MiuixTerminal
import com.bshell.sender.miuix.session.SessionCenter
import com.bshell.sender.miuix.session.TerminalSession
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.theme.MiuixTheme

/**
 * 终端页 —— 阶段 1 的**最高风险**一页，所以先做它。
 *
 * 三块（从上到下）：
 *   1. 顶栏：状态行当标题（紧凑款，屏幕空间优先），右侧一个连接 / 断开
 *   2. 终端本体：`AndroidView(TerminalView)` —— 原版那个 2017 行的模拟器**一行没重写**，
 *      连 ANSI 解析、选区、宽字符、备用屏幕、鼠标上报全都是它原来的实现
 *   3. 功能键行 + 输入行
 *
 * **没连上时**显示一条最简连接条（地址 / 端口 / token / 常驻 shell）。这只是为了让
 * 阶段 1 能真机试起来，阶段 2 会把完整的连接设置搬到第 ① 栏去，会话控制器不用动。
 *
 * **输入法**：终端区域挂 `imePadding()`，让 Compose 自己处理键盘占位。
 * 原版那套「按字段名单收起内容区」的逻辑在这里**不存在**——那正是「大片空白 /
 * 输入框被藏」那类 bug 的来源（原版 §4.8）。
 */
@Composable
fun TerminalPage(
    session: TerminalSession,
    sessions: SessionCenter,
    onRequestConnect: () -> Unit,
) {
    // ★ 2026-10-06（会话/历史）：覆盖层**顶掉整页** ✓ —— 和传输页打开浏览器
    //   （`TransferPage` 里的 `BrowserScreen`）是同一个模式 ✓：
    //   不做弹窗 ✗（Compose 里弹窗的层次更容易出问题 ✓），直接让位 ✓
    //   底栏还在 ✓ 用户随时能切走 ✓（切走时 `HorizontalPager` 会丢掉这一页 ✓
    //   而"覆盖层开没开"记在 `SessionCenter` 里 ✗ 所以回来还是开着 ✓ —— 这是刻意的 ✓）
    if (sessions.overlayOpen) {
        // 入场动画只包在外面这一层 ✓ —— if + return 骨架、读写的状态一个字没动 ✓
        OverlayEntry {
            SessionHistoryScreen(
                sessions = sessions,
                onClose = { sessions.closeOverlay() },
            )
        }
        return
    }

    var codexPanelOpen by remember { mutableStateOf(false) }
    if (codexPanelOpen) {
        CodexLaunchPanel(
            session = session,
            onClose = { codexPanelOpen = false },
        )
        return
    }

    // ★ 第 132 轮：终端本体换成 Termux 的实现（`MiuixTerminal` 是本项目的接线层）。
    //   CTRL/ALT/鼠标上报/焦点这些状态现在都由它持有（都是 Compose state ✓
    //   页面直接读就会重组 ✓），这里不再各存一份 —— 免得两边不同步 ✗
    var terminal by remember { mutableStateOf<MiuixTerminal?>(null) }
    var commandText by remember { mutableStateOf("") }

    // ★ 断开连接后把功能键恢复原样（用户 2026-10-05 要的 ✓）
    //   盯 `session.connected` 而不是只挂在「断开」按钮上 ✗ ——
    //   远端 shell 自己退出、链路报错、自动重连……**所有**断开路径都会走到这里 ✓
    LaunchedEffect(session.connected) {
        if (!session.connected) terminal?.resetModifiers()
        // ★ 会话/历史：断开时附着**已经不存在了** ✗ 要把"当前附着"那行改口 ✓
        //   （同一个 `session.connected` 就是天然的挂点 ✓ 不另加回调 ✓）
        sessions.onConnectionChanged(session.connected)
    }

    // 「关闭」输入框用：清掉焦点（输入法跟着收）✓ 再显式收一次键盘更稳 ✓
    val focusManager = LocalFocusManager.current
    val keyboard = LocalSoftwareKeyboardController.current

    // ⚠️ `imePadding()` 必须挂在**整个 Column** 上，不能挂在中间的终端视图上 ✗
    //
    // 挂在终端视图上的后果（用户在真机上拍给我看的）：那个视图自己加了"键盘高度"的内边距 ✗
    // → 终端内部缩成一条黑带 ✓ 那块内边距区域**没有任何内容**，看起来就是"一片莫名的空白" ✗
    // → 而整个 Column 的高度**没有缩** ✓ 于是功能键行与输入行被顶到**键盘底下**看不见了 ✗
    //
    // 挂在这里：整页一起缩 ✓ 终端按 weight 分到剩余空间 ✓ 键盘上方依次是
    // 终端 → 功能键行 → 输入行 ✓ 全都可见 ✓
    Column(Modifier.fillMaxSize().imePadding()) {
        // 顶栏压到最小 ✗ —— 标题与底栏文字重复（用户要求去掉），但**按钮要留** ✓
        // 所以这里不用任何 TopAppBar 组件，就是一行：左边状态、右边按钮，
        // 高度 = 状态栏 inset + 4dp 上下留白 ✓ 比原来的大标题顶栏矮一大截 ✓
        Row(
            Modifier
                .fillMaxWidth()
                .windowInsetsPadding(WindowInsets.statusBars)
                .padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = stringResource(
                    if (session.connected) R.string.miuix_connected_short else R.string.miuix_disconnected_short,
                ),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            )
            val sessionId = sessions.currentId
            if (sessionId.isNotBlank()) {
                Text(
                    text = sessions.titleOf(sessionId),
                    modifier = Modifier
                        .weight(1f)
                        .clickable {
                            sessions.selectOverlayTab(SessionCenter.TAB_LIVE)
                            sessions.openOverlay()
                        }
                        .padding(start = 8.dp, end = 8.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (sessionId.isBlank()) Spacer(Modifier.weight(1f))
            Box(
                Modifier
                    .clickable {
                        // ★ 右下角那颗"连接"**直接连**连接设置里选中的那台设备 ✓（第 129 轮）
                        //
                        // 用户原话："终端右上角的连接应该直接连接连接设置中选中的设备，
                        // 而不是「去连接」" ✓ —— 原来断开时点它只是跳到连接页 ✗
                        // 现在参数全取存盘那份（`connectSaved()` ✓ 和连接页同一批键 ✓）；
                        // 想看/改设置，底部页签的「连接设置」一直都在 ✓ 没丢入口 ✓
                        if (session.connected) session.disconnect() else session.connectSaved()
                    }
                    .background(
                        if (session.connected) Color(0xFFD9534F) else MiuixTheme.colorScheme.primary,
                        RoundedCornerShape(14.dp),
                    )
                    .padding(horizontal = 14.dp, vertical = 6.dp),
            ) {
                Text(
                    text = stringResource(
                        if (session.connected) R.string.miuix_disconnect else R.string.miuix_connect,
                    ),
                    style = MiuixTheme.textStyles.button,
                    color = Color.White,
                )
            }
        }

        AndroidView(
            factory = { ctx ->
                // ★ **复用同一个终端对象**（第 82 轮修，第 132 轮继续沿用）
                //
                // 用户报的："切一下其他界面再切回来，原来的服务端信息没有了，也没有提示符" ✓
                // 原因：`AndroidView` 在离开组合时会把 View 丢掉 ✗，回来时 `factory` 又建一个**空的** ✗
                //   —— 会话本身还活着，只是屏幕上那屏内容没人再画它 ✗
                //
                // 修法：会话里存着那个终端对象（`session.terminal` ✓），
                //       这里把它的 **View 摘下来重新挂上** ✓（对象本身不重建 ✓）
                val reused = session.terminal
                val term = reused ?: MiuixTerminal(ctx, session).also { session.terminal = it }
                (term.view.parent as? ViewGroup)?.removeView(term.view)
                terminal = term
                // ★ 会话/历史：视图刚挂上来（或复用了旧的那个 ✓）——
                //   把"覆盖层开着 ⇒ 暂停拉回提示符"补上 ✓，
                //   并把攒着的**回放字节**喂进去 ✓（用户在连接页连上、自动附回先成功的那种时序 ✓）
                sessions.onTerminalAttached(term)
                term.view
            },
            // 回调**每次重组都重挂一遍** ✓ —— 复用 View 之后，旧的 lambda 指向的是
            // **上一份**已销毁的 Compose state ✗（点 CTRL 界面不会亮 ✓）所以必须刷新 ✓
            update = { },
            // ★ 这里原来挂了一层 `pointerInteropFilter`（多指时关掉 pager 翻页 ✗）——
            //   第 132 轮改成"终端页整个禁止手势翻页"之后它就**只剩开销** ✓
            //   多绕一圈 Compose 指针系统会给双指手势加延迟 ✓（用户报的"不跟手"之一 ✓）
            //   所以第 133 轮删掉 ✓ 硬保证仍在 `MainShell` 的 `gesturePagingAllowed` ✓
            modifier = Modifier.weight(1f).fillMaxWidth(),
        )

        KeyRow(
            ctrlLock = terminal?.ctrlLock ?: MiuixTerminal.KeyLock.OFF,
            altLock = terminal?.altLock ?: MiuixTerminal.KeyLock.OFF,
            mouseReporting = terminal?.mouseReporting == true,
            terminal = terminal,
            onToggleCtrl = { terminal?.cycleCtrl() },
            onToggleAlt = { terminal?.cycleAlt() },
            onZoom = { delta -> terminal?.zoomBy(delta) },
            // ★ 会话/历史（2026-10-06）：第 3 排那颗新键的落点 ✓
            onOpenSessions = { sessions.openOverlay() },
            onOpenCodex = { codexPanelOpen = true },
        )

        // 焦点在终端里时**收起输入框** ✓（用户第 3 条）—— 这时键盘的按键直接进终端，
        // 输入框白占一整行 ✗
        //
        // 但**不能没有回来的路** ✗：直接隐藏会变成"进得去出不来"（焦点在终端、键盘也在，
        // 页面上没有别的地方可点）✓ 所以换成一个小按钮：点它取消终端焦点 → 输入框回来 ✓
        // （这就是方案 A ✓）
        if (terminal?.focused == true) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    stringResource(R.string.miuix_terminal_direct),
                    modifier = Modifier.weight(1f),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                // 不用 SmallButton：它是别的页面文件里的 **private** 函数 ✗
                // （同包也不能跨文件用 ✓ 编译报 "it is private in file" 很直白）
                // 这里内联一颗，和顶栏那颗同款样式 ✓
                Box(
                    Modifier
                        .clickable {
                            terminal?.clearFocus()
                        }
                        .background(MiuixTheme.colorScheme.primary, RoundedCornerShape(14.dp))
                        .padding(horizontal = 14.dp, vertical = 6.dp),
                ) {
                    Text(
                        text = stringResource(R.string.miuix_use_input),
                        style = MiuixTheme.textStyles.button,
                        color = Color.White,
                    )
                }
            }
        } else {
        InputRow(
            command = commandText,
            onCommand = { commandText = it },
            onSend = {
                // shell 模式下命令走 PTY，要带回车（相当于敲了回车）；
                // exec 模式走 EXEC 帧，**不能**加换行 —— 命令由服务端解释执行。
                if (session.grantedMode == TerminalSession.MODE_SHELL) {
                    session.sendRaw("$commandText\r".toByteArray(Charsets.UTF_8))
                } else {
                    session.sendCommand(commandText)
                }
                commandText = ""
            },
            onCancel = { session.cancel() },
            onClose = {
                // 输入框空着时按「关闭」= 把这行收起来 ✓（用户报的"开了关不掉"）
                focusManager.clearFocus()
                keyboard?.hide()
            },
        )
        }
    }
}

// ---------------------------------------------------------------------------
// 覆盖层的入场动画（只进不出 ✓）
// ---------------------------------------------------------------------------

/**
 * 给覆盖层套一层「淡入 + 上滑」的入场：alpha 0 到 1、从下方 24dp 滑到位，
 * 时长取 Motion 的 standard 档（250 毫秒，FastOutSlowInEasing ✓）。
 *
 * 为什么只有入场：关闭覆盖层时它必须立刻消失（零退出动画）✓ ——
 * 所以这里刻意不用 AnimatedVisibility（那条路会带出退出动画，把关的动作拖慢 ✗），
 * 也不去动 if (sessions.overlayOpen) { ...; return } 那个骨架 ✓。
 *
 * 实现上只让 Animatable 从 0 走到 1，再把这个进度读出来画层属性 ✓
 * （alpha / translationY 都是纯视觉，不改布局、不碰任何业务状态 ✓）。
 */
@Composable
private fun OverlayEntry(content: @Composable () -> Unit) {
    // 每次进组合都从 0 重新起 ⇒ 打开一次就播一次入场 ✓
    val progress = remember { Animatable(0f) }
    LaunchedEffect(Unit) {
        progress.animateTo(1f, standardTween())
    }
    // 进度值在 graphicsLayer 的 lambda 里读 ✓（2026-10-07 审计的 perf 建议）：
    // 这个 lambda 每帧执行、读到的快照 state 只让**这一层**失效重绘 ✗
    // 不会让 Box 与 content() 整棵子树跟着重组 ✓ —— 覆盖层节点多，
    // 若在组合期读，入场 250 毫秒内会每帧重组整棵子树（低端机可能卡一下）✓。
    // 层属性只改 alpha 与位移，不改尺寸、不碰任何业务状态 ✓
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
// 功能键行：两排，照原版（15 个键，方向键顺序也是原版那个 L/D/U/R）
// ---------------------------------------------------------------------------

@Composable
private fun KeyRow(
    ctrlLock: MiuixTerminal.KeyLock,
    altLock: MiuixTerminal.KeyLock,
    mouseReporting: Boolean,
    terminal: MiuixTerminal?,
    onToggleCtrl: () -> Unit,
    onToggleAlt: () -> Unit,
    onZoom: (Float) -> Unit,
    onOpenSessions: () -> Unit,
    onOpenCodex: () -> Unit,
) {
    val esc = stringResource(R.string.key_esc)
    val tab = stringResource(R.string.key_tab)
    // 三态（用户 2026-10-05 要的）：
    //   关闭 = 原样；单次 = 琥珀色（只管下一个键 ✓）；锁定 = 蓝色 + ✓（管所有键 ✓）
    val lockedColor = MiuixTheme.colorScheme.primary
    val onceColor = Color(0xFFFFB300)
    val ctrl = stringResource(
        if (ctrlLock == MiuixTerminal.KeyLock.LOCKED) R.string.key_ctrl_on else R.string.key_ctrl,
    )
    val alt = stringResource(
        if (altLock == MiuixTerminal.KeyLock.LOCKED) R.string.key_alt_on else R.string.key_alt,
    )
    val ctrlColor = when (ctrlLock) {
        MiuixTerminal.KeyLock.LOCKED -> lockedColor
        MiuixTerminal.KeyLock.ONCE -> onceColor
        MiuixTerminal.KeyLock.OFF -> Color(0xFFD0D0D0)
    }
    val altColor = when (altLock) {
        MiuixTerminal.KeyLock.LOCKED -> lockedColor
        MiuixTerminal.KeyLock.ONCE -> onceColor
        MiuixTerminal.KeyLock.OFF -> Color(0xFFD0D0D0)
    }
    val left = stringResource(R.string.key_left)
    val down = stringResource(R.string.key_down)
    val up = stringResource(R.string.key_up)
    val right = stringResource(R.string.key_right)
    val dash = stringResource(R.string.key_dash)
    val slash = stringResource(R.string.key_slash)
    val pipe = stringResource(R.string.key_pipe)
    val home = stringResource(R.string.key_home)
    val more = stringResource(R.string.key_more)
    val paste = stringResource(R.string.key_paste)
    val mouse = stringResource(if (mouseReporting) R.string.key_mouse_on else R.string.key_mouse)
    // ★ 会话/历史那颗键的字样（`key_sessions` ✓ 中英各一份 ✓）
    val sessions = stringResource(R.string.key_sessions)
    val codex = stringResource(R.string.key_codex)
    val zoomOut = stringResource(R.string.miuix_zoom_out)
    val zoomIn = stringResource(R.string.miuix_zoom_in)

    val context = LocalContext.current

    Column(Modifier.fillMaxWidth().background(Color(0xFF1A1A1E))) {
        Row(Modifier.fillMaxWidth()) {
            Key(esc, Modifier.weight(1f)) { terminal?.sendBytes(byteArrayOf(0x1B)) }
            Key(ctrl, Modifier.weight(1f), color = ctrlColor) { onToggleCtrl() }
            Key(alt, Modifier.weight(1f), color = altColor) { onToggleAlt() }
            Key(tab, Modifier.weight(1f)) { terminal?.sendBytes(byteArrayOf(0x09)) }
            Key(left, Modifier.weight(1f)) { terminal?.sendBytes("\u001b[D".toByteArray()) }
            Key(down, Modifier.weight(1f)) { terminal?.sendBytes("\u001b[B".toByteArray()) }
            Key(up, Modifier.weight(1f)) { terminal?.sendBytes("\u001b[A".toByteArray()) }
            Key(right, Modifier.weight(1f)) { terminal?.sendBytes("\u001b[C".toByteArray()) }
        }
        Row(Modifier.fillMaxWidth()) {
            Key(zoomOut, Modifier.weight(1f)) { onZoom(-MiuixTerminal.TEXT_SIZE_STEP_PX) }
            Key(zoomIn, Modifier.weight(1f)) { onZoom(MiuixTerminal.TEXT_SIZE_STEP_PX) }
            Key(dash, Modifier.weight(1f)) { terminal?.sendBytes("-".toByteArray()) }
            Key(slash, Modifier.weight(1f)) { terminal?.sendBytes("/".toByteArray()) }
            Key(pipe, Modifier.weight(1f)) { terminal?.sendBytes("|".toByteArray()) }
            Key(home, Modifier.weight(1f)) { terminal?.sendBytes("~".toByteArray()) }
            Key(more, Modifier.weight(1f)) { terminal?.sendBytes(">".toByteArray()) }
            Key(paste, Modifier.weight(1f)) { terminal?.pasteFromClipboard() }
        }
        Row(Modifier.fillMaxWidth()) {
            // 会话、Codex 与鼠标都放在第三排，入口始终可见。
            //   （用户要的："键区新增一颗键（第 3 排「鼠标」旁边）"✓）
            //   它的落点是**整页覆盖层**：在线会话 + 历史输出只读回看 ✓
            Key(sessions, Modifier.weight(1f)) { onOpenSessions() }
            Key(codex, Modifier.weight(1f)) { onOpenCodex() }
            // 鼠标键是**逃生出口**：鼠标模式由远端程序打开的，程序崩了就没人发关闭序列，
            // 那时点屏幕只发鼠标事件、连输入法都拉不起来（终端等于被卡死）。
            Key(mouse, Modifier.weight(1f)) {
                if (terminal?.isMouseReporting() == true) {
                    terminal.disableMouseReporting()
                }
                android.widget.Toast
                    .makeText(context, R.string.mouse_off_toast, android.widget.Toast.LENGTH_SHORT)
                    .show()
            }
        }
    }
}

@Composable
private fun Key(
    label: String,
    modifier: Modifier = Modifier,
    color: Color = Color(0xFFD0D0D0),
    onClick: () -> Unit,
) {
    Box(
        modifier
            .height(38.dp)
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = color,
            style = TextStyle(fontSize = 12.sp, fontFamily = FontFamily.Monospace),
        )
    }
}

// ---------------------------------------------------------------------------
// 输入行
// ---------------------------------------------------------------------------

@Composable
private fun InputRow(
    command: String,
    onCommand: (String) -> Unit,
    onSend: () -> Unit,
    onCancel: () -> Unit,
    onClose: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Row(
            Modifier
                .weight(1f)
                .height(40.dp)
                .background(Color(0x14808080), shape = RoundedCornerShape(8.dp))
                .padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
                if (command.isEmpty()) {
                    Text(
                        stringResource(R.string.miuix_command_hint),
                        style = MiuixTheme.textStyles.footnote2,
                        color = Color(0xFF909090),
                    )
                }
                BasicTextField(
                    value = command,
                    onValueChange = onCommand,
                    singleLine = true,
                    textStyle = TextStyle(fontSize = 14.sp, color = MiuixTheme.colorScheme.onSurface),
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                    keyboardActions = KeyboardActions(onSend = { onSend() }),
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            // ★ 圆圈里的 ✕：**一键清空输入框** ✓（用户要的）
            // 只在有字的时候出现 ✓（空的时候显示它反而像个"删除"按钮，容易误解 ✓）
            if (command.isNotEmpty()) {
                Box(
                    Modifier
                        .size(22.dp)
                        .background(Color(0x33808080), CircleShape)
                        .clickable { onCommand("") },
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        "✕",
                        style = MiuixTheme.textStyles.footnote2,
                        color = MiuixTheme.colorScheme.onSurface,
                    )
                }
            }
        }
        // ★ 「取消」在**输入框空着**的时候改成「关闭」✓（用户要的）
        // 理由很实在：空着的时候"取消"没有对象可取消 ✗ —— 用户真正想干的是
        // **把输入框收起来**（键盘挡住半个屏幕 ✗）✓ 而原来按了它什么都不会发生 ✓
        Text(
            text = stringResource(
                if (command.isEmpty()) R.string.miuix_close_input else R.string.miuix_cancel,
            ),
            modifier = Modifier
                .clickable { if (command.isEmpty()) onClose() else onCancel() }
                .padding(horizontal = 6.dp),
            style = MiuixTheme.textStyles.button,
        )
        Text(
            text = stringResource(R.string.miuix_send),
            modifier = Modifier.clickable(onClick = onSend).padding(horizontal = 6.dp),
            style = MiuixTheme.textStyles.button,
        )
    }
}

