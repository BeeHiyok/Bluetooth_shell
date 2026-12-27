package com.bshell.sender.miuix.ui

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.layout.systemBars
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.rememberVectorPainter
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import com.bshell.sender.R
import com.bshell.sender.miuix.session.SessionCenter
import com.bshell.sender.miuix.session.ShellLinkSessionApi
import com.bshell.sender.miuix.session.TerminalSession
import kotlinx.coroutines.launch
import top.yukonga.miuix.kmp.basic.NavigationBar
import top.yukonga.miuix.kmp.basic.NavigationBarItem
import top.yukonga.miuix.kmp.basic.Scaffold
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.icon.MiuixIcons
import top.yukonga.miuix.kmp.icon.extended.Folder
import top.yukonga.miuix.kmp.icon.extended.Link
import top.yukonga.miuix.kmp.icon.extended.Settings
import top.yukonga.miuix.kmp.theme.MiuixTheme

/**
 * -m 版的四栏外壳。
 *
 * **信息架构**（与原版 74 个控件一一对应，一个功能都不丢，详见 docs/miuix-ui-plan.md §3）：
 *
 * | 栏 | 对应原来的什么 |
 * |---|---|
 * | ① 连接设置 | 设备下拉 / 扫描 / 手动 IP / 传输方式 / 执行身份 / token / 连接按钮 / 状态行 |
 * | ② 终端 | `terminalView` + 14 键功能行 + 输入框 + 发送 / 取消 |
 * | ③ 文件传输 | 对端与路径卡片 + 上传 / 下载 / 浏览 + 进度 + 目录浏览器 |
 * | ④ 设置 | 超时 / 常驻 shell / 界面行为 / 权限 / 关于 |
 *
 * **为什么用 `HorizontalPager` 而不是自己切 Composable：**
 * 手指左右滑和点底栏必须改**同一个** page 状态。自己写两套（滑动一套、点击一套）
 * 就会出现"滑到第 2 页但底栏还亮着第 1 项"这种不同步 —— 原版那套 visibility
 * 手工切换的老毛病就是这么来的。这里 `pagerState` 是唯一来源。
 *
 * **顶栏不在 Scaffold 里统一给**：终端页要的是紧凑款（屏幕空间最宝贵），
 * 其余三页是大标题款，所以由每一页自己渲染 `TopAppBar`。
 *
 * 阶段 1 只把终端页做成真的，另外三页是占位（阶段 2–4 逐个替换）。
 */
@Composable
fun MainShell() {
    var selected by rememberSaveable { mutableIntStateOf(0) }
    val pagerState = rememberPagerState(pageCount = { Tabs.size })
    val scope = rememberCoroutineScope()

    // ★ 2026-10-05 第二次修"捏合把页面滑走"：一次捏合总是从**一根手指**开始 ✗，
    //   那一瞬间 pager 已经在跟手拖动了 ✓ 等第二根手指落下再关开关 ✗
    //   **已经在进行中的拖动不会因此取消** ✗ → 所以改成硬保证：
    //   **终端页整个禁止手势翻页** ✓（换页走底栏点按 ✓ 程序化滚动不受影响 ✓）
    //   原来那层"多指回调 + pagerScrollEnabled"在 §36.12 一并删掉了 ✓
    //   —— 它同时也是一层多余的 Compose 触摸拦截，会给双指手势加延迟 ✗
    val gesturePagingAllowed = selected != TERMINAL_PAGE

    // 会话控制器在**外壳这一层**持有：终端页靠它收发数据，阶段 2 的连接设置页
    // 会用同一个实例发起连接，阶段 3 的文件传输也从它拿 link。
    // 放这里而不是放终端页里，是因为 AndroidView 会随翻页/重组销毁重建，而会话不该跟着没。
    val context = LocalContext.current
    val session = remember { TerminalSession(context.applicationContext) }

    // ★ 会话/历史（2026-10-06）：和 `TerminalSession` **同寿** ✓ ——
    //   覆盖层"开着没开"这个状态必须跨页签活着 ✗（放终端页里的话，一翻页
    //   `HorizontalPager` 把那一页丢掉 ✓ 状态跟着没 ✓ 用户切回来覆盖层就自己关了 ✗）。
    //   它同时也持有"自动附回上次会话"的逻辑（挂 `session.onHandshakeDone` ✓ 见其 init ✓）。
    //
    //   第三个参数就是**协议侧那道门** ✓：`ShellLinkSessionApi` 把 `SESSION_*` 接到
    //   `ShellLink` 上（协议 v2 ✓）。执行端是 v1 / 还没握手时它 `available = false` ✓
    //   界面会如实说"这台执行端还没报 v2"，而不是显示一个空列表让用户以为没有会话 ✗。
    val sessions = remember {
        SessionCenter(context.applicationContext, session, ShellLinkSessionApi(session))
    }

    // 手指滑动之后，把底栏的高亮跟过去。`snapshotFlow` 只在这一项真的变化时回调。
    LaunchedEffect(pagerState) {
        snapshotFlow { pagerState.currentPage }.collect { selected = it }
    }

    // ★ 返回键的落点（用户 2026-10-04 要的）：
    // 在**非**「连接设置」的页签上按返回 → 回「连接设置」✓ 而不是直接退出 App ✗
    // 在「连接设置」上按返回 → 交回系统（原来的行为 ✓ 退出/回桌面 ✓）
    androidx.activity.compose.BackHandler(enabled = selected != 0) {
        scope.launch { pagerState.animateScrollToPage(0) }
    }

    // 页面内容抽成一个 lambda：下面宽屏/窄屏两套外壳共用它，
    // 免得同一个 `when` 抄两遍（抄两遍迟早有一边忘了改 ✗）。
    val pageContent: @Composable (Int) -> Unit = { page ->
        when (page) {
            0 -> ConnectPage(session)
            1 -> TerminalPage(session = session, sessions = sessions) {
                // 终端页未连接时那颗按钮的落点：跳回第 ① 栏。
                // 连接入口**只有一处**，不在终端页再摆一条连接条 ——
                // 两处都能连就会两处状态打架（原版 §4.8 那类 bug 的根源）。
                scope.launch { pagerState.animateScrollToPage(0) }
            }
            2 -> TransferPage(session) {
                // 落点提示里的「去授权」直接把用户送到设置页
                scope.launch { pagerState.animateScrollToPage(3) }
            }
            else -> SettingsPage(session)
        }
    }

    // 阶段 5：宽屏（≥600dp，平板/横屏）改成「左侧竖排导航 + 右侧内容」。
    //
    // **竖栏是自画的 `Column`，没有用 Miuix 的 NavigationRail**：
    // 一是本项目要闭源、尽量少依赖；二是这个会话里我已经两次因为用了
    // **没核过签名**的 Miuix API 而编译不过 ✗（`MiuixTheme.dimens` / `MiuixIcons.Extended.Link`），
    // 自画 4 项竖栏只要几十行，且每个 API 都是这个文件里已经在用的 ✓
    //
    // 判据用 `screenWidthDp` 而不是像素：像素密度差异太大，600dp 是 Android 官方的
    // 平板分界线（也和 `sw600dp` 资源限定符一致）✓
    val wide = LocalConfiguration.current.screenWidthDp >= 600

    // 键盘是否弹起。用来决定"还要不要按底栏高度给内容留白" ✗
    val imeOpen = WindowInsets.ime.getBottom(LocalDensity.current) > 0

    if (wide) {
        Row(Modifier.fillMaxSize()) {
            Column(
                Modifier
                    .width(88.dp)
                    .fillMaxHeight()
                    .background(MiuixTheme.colorScheme.surfaceContainer)
                    // ⚠️ 竖栏**必须避开系统栏** ✗ —— 第 80 轮用 `wm size 2560x1600` +
                    // `wm density 240` 模拟平板时抓到：不加这一句，第一项「连接设置」
                    // 会钻到状态栏（时钟/信号图标）底下，图标与文字被压住一半 ✓
                    // 窄屏那套有 `Scaffold` 负责让位，这套是自画的 `Column`，得自己让 ✓
                    .windowInsetsPadding(WindowInsets.systemBars)
                    .padding(vertical = 12.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Tabs.forEachIndexed { index, tab ->
                    val on = selected == index
                    val tint = if (on) {
                        MiuixTheme.colorScheme.primary
                    } else {
                        MiuixTheme.colorScheme.onSurfaceVariantSummary
                    }
                    Column(
                        Modifier
                            .fillMaxWidth()
                            .clickable {
                                // 和底栏一样：只让 pager 滚，selected 由 snapshotFlow 同步 ✓
                                scope.launch { pagerState.animateScrollToPage(index) }
                            }
                            .background(
                                if (on) MiuixTheme.colorScheme.primary.copy(alpha = 0.14f)
                                else androidx.compose.ui.graphics.Color.Transparent,
                                RoundedCornerShape(16.dp),
                            )
                            .padding(vertical = 10.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        // 用 rememberVectorPainter + Image，而不是某个 Icon 组件：
                        // 这样只需要 ImageVector（导航栏那边已经在用 ✓）不引入新 API ✓
                        Image(
                            painter = rememberVectorPainter(tab.icon),
                            contentDescription = null,
                            colorFilter = ColorFilter.tint(tint),
                            modifier = Modifier.size(24.dp),
                        )
                        Spacer(Modifier.height(4.dp))
                        Text(
                            stringResource(tab.labelRes),
                            style = MiuixTheme.textStyles.footnote2,
                            color = tint,
                        )
                    }
                }
            }
            HorizontalPager(
                state = pagerState,
                modifier = Modifier.weight(1f).fillMaxHeight(),
                userScrollEnabled = gesturePagingAllowed,
            ) { page -> pageContent(page) }
        }
    } else {
        Scaffold(
            bottomBar = {
                NavigationBar {
                    Tabs.forEachIndexed { index, tab ->
                        NavigationBarItem(
                            selected = selected == index,
                            onClick = {
                                // 点底栏 = 让 pager 滚过去。不直接改 selected：
                                // 那样会出现"高亮立刻变了、内容还在滑动中"的错位。
                                scope.launch { pagerState.animateScrollToPage(index) }
                            },
                            icon = tab.icon,
                            label = stringResource(tab.labelRes),
                        )
                    }
                }
            },
        ) { padding ->
            HorizontalPager(
                state = pagerState,
                userScrollEnabled = gesturePagingAllowed,
                modifier = Modifier.fillMaxSize().padding(
                    top = padding.calculateTopPadding(),
                    // **键盘弹起时不再留底栏的高度** ✗ —— 底栏已经被键盘盖住了，
                    // 但 Scaffold 仍按它的高度给内容留白 ✓ 于是"输入行与键盘之间"
                    // 悬出一条空白（用户截图圈的就是它 ✓ 我装真机后复现确认 ✓）。
                    bottom = if (imeOpen) 0.dp else padding.calculateBottomPadding(),
                ),
            ) { page -> pageContent(page) }
        }
    }
}

/**
 * 底栏四项。图标取自 MIUIX 的 `miuix-icons`（唯一手画的是终端那颗）。
 *
 * 访问器形式是用 javap 从 AAR 里确认的，不是猜的：每颗图标是 `MiuixIcons` 上的
 * **扩展属性**，而且有四个字重变体 —— `MiuixIcons.Xxx`（默认）/ `MiuixIcons.Light.Xxx`
 * / `MiuixIcons.Regular.Xxx` / `MiuixIcons.Heavy.Xxx`。这里用默认字重。
 */
private data class Tab(val icon: ImageVector, val labelRes: Int)

/**
 * 终端页在 [Tabs] 里的下标（0 连接设置 / 1 终端 / 2 文件传输 / 3 设置）。
 *
 * 它有一个额外用途 ✗：**终端页禁止手势翻页** ✓ —— 终端自己要用双指捏合缩放 ✓
 * 和 pager 的横滑是竞争关系，而 pager 在上层 ✗（用户 2026-10-05 两次反馈
 * "放大缩小会把页面滑走" ✓）。换页仍然可以走底栏点按 ✓
 * （`animateScrollToPage` 是程序化滚动 ✗ 不受 `userScrollEnabled` 影响 ✓）。
 */
private const val TERMINAL_PAGE = 1

private val Tabs: List<Tab> = listOf(
    Tab(MiuixIcons.Link, R.string.tab_connect),
    Tab(TerminalTabIcon, R.string.tab_terminal),
    Tab(MiuixIcons.Folder, R.string.tab_transfer),
    Tab(MiuixIcons.Settings, R.string.settings_menu),
)

// 阶段 2–4 的占位页已经全部换成真页面（连接设置 / 文件传输 / 设置），
// 原来那个 `PlaceholderPage` 连同它的两个 import 一并删掉了 ——
// 留着死代码会让后面接手的人以为"还有一页没做" ✗


