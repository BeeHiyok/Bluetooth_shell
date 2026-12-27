package com.bshell.sender.miuix.ui

import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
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
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.windowInsetsTopHeight
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.bshell.sender.BshNative
import com.bshell.sender.R
import com.bshell.sender.miuix.session.TerminalSession
import com.bshell.sender.miuix.session.TransportChoice
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.theme.MiuixTheme

/**
 * 第 ④ 栏：设置。
 *
 * **本轮的重点是「存储权限」** —— 上一轮端到端测试暴露的缺口：
 * 没有「所有文件访问」权限时，下载会按设计回退到应用私有目录
 * （`/sdcard/Android/data/<包名>/files/`），而系统文件管理器**通常不让用户进那里** ✗，
 * 于是用户会以为「下载没成功」（实测就是这么误判的）。
 *
 * 原版把入口放在右上角 `⋮` 菜单里；这里放到设置页，因为它是个**长期状态**，
 * 放在菜单里用户点完就忘了自己给没给过权限。
 */
@Composable
fun SettingsPage(session: TerminalSession) {
    val context = LocalContext.current

    var textSize by remember { mutableStateOf(session.savedTextSizePx()) }
    var shellMode by remember { mutableStateOf(session.loadShellDefault()) }
    // 默认关 = 干净回显（详见 TerminalSession.loadKeepLineEditor 的注释）
    var keepEditor by remember { mutableStateOf(session.loadKeepLineEditor()) }
    // 默认关 = token 空着点连接会先提醒（原客户端行为，见 loadAllowEmptyToken ✓）
    var allowEmptyToken by remember { mutableStateOf(session.loadAllowEmptyToken()) }
    // 设备列表的两个过滤开关（用户 2026-10-04 要的）✓
    var hideAudio by remember { mutableStateOf(session.loadHideAudio()) }
    var hideUnnamed by remember { mutableStateOf(session.loadHideUnnamed()) }
    // 文件传输通道（默认「自动」= 先 WiFi 后蓝牙）✓
    // 状态由 TerminalSession 统一持有，传输页与本页即时同步。
    // ★ 会话/历史（2026-10-06）：重连后自动附回上次那个会话（默认**开** ✓ 用户要的 ✓）
    var autoAttach by remember { mutableStateOf(session.loadAutoAttachSession()) }

    // ⚠️ 滚动位置要**在提前 return 之前**建好 ✗ ——
    // 原来 `rememberScrollState()` 在下面那个 Column 里 ✓ 而打开许可页时整个设置页
    // 会被 `return` 掉 ✗ → 滚动状态跟着没了 ✓ 关掉许可页就**跳回顶部**（用户报的）✓
    // 提到这里：状态归设置页所有 ✓ 开关许可页都不影响它 ✓
    val scroll = rememberScrollState()
    // 用字符串承载：0 在协议里是「用服务端默认」，界面上显示成**空框**更直观
    // （提示文字会说明「留空 = 服务端默认」）。
    var timeoutText by remember {
        val v = session.loadTimeoutDefault()
        mutableStateOf(if (v == 0) "" else v.toString())
    }
    var showing by remember { mutableStateOf<String?>(null) } // 正在看的许可文件
    // ★ 许可页**盖在设置页上面**（用户 2026-10-04 要的"打开/关闭动画"）
    //
    // 原来是 `if (showing != null) { LicenseScreen(...); return }` ✗ ——
    // 整页"啪"地换掉 ✓ 没有任何过渡 ✗ 而且设置页被整个丢掉（滚动位置也跟着没了 ✗ 第 83 轮修过一半 ✓）
    // 现在：设置页**始终在下面活着** ✓ 许可页用 AnimatedVisibility 淡入 + 轻微侧移 ✓
    //
    // `lastShown` 是必需的 ✗：`showing` 变 null 时**退出动画还在播** ✓
    // 这时若直接读 `showing` 会拿到 null ✗ → 内容会闪成空/错的那一份 ✓ 所以记住最后一个名字 ✓
    var lastShown by remember { mutableStateOf("oss") }
    if (showing != null) lastShown = showing!!

    // 打开许可页时，返回键先关它 ✓（不然一按返回就跳回「连接设置」页签 ✗ 不直观）
    androidx.activity.compose.BackHandler(enabled = showing != null) { showing = null }

    // 6~10 用运行时权限；11+ 走「所有文件访问」特殊权限（下面单独跳设置页）
    val legacyPermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { }

    var hasAllFiles by remember { mutableStateOf(hasAllFilesAccess(context)) }

    Box(Modifier.fillMaxSize()) {

    Column(Modifier.fillMaxSize()) {
        Spacer(Modifier.windowInsetsTopHeight(WindowInsets.statusBars))

        Column(
            Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(scroll)
                .padding(horizontal = 12.dp),
        ) {
            // ---- 权限：**挪到页面最下面**（用户 2026-10-04 要求）----
            // 原先在第一屏 ✗ —— 用户的原话是"申请权限那里添加所有应用需要的权限并把它移到下面去" ✓
            // 现在这里只剩一句指路，真正那张表在「关于」下面 ✓
            // （挪下去的理由：权限是**一次性设置** ✓ 而"连接默认值/界面/关于"才是天天看的 ✓）

            // ---- 连接默认值 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_defaults))
            Card {
                SwitchRow(
                    label = stringResource(R.string.miuix_shell_default),
                    checked = shellMode,
                ) {
                    shellMode = it
                    session.saveShellDefault(it)
                }
                Text(
                    text = stringResource(R.string.miuix_shell_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                // ★ 回显 vs 历史键的取舍（用户要的开关）✓
                // 关（默认）= 连接时给远端发 `set +o emacs`：长命令回显干净 ✓ 但 ↑/↓ 失效 ✗
                // 开 = 不关编辑器：↑/↓ 能翻历史 ✓ 但长命令回显会碎片化 ✗
                // 两边的实测证据：docs/miuix-progress.md §11 ✓
                SwitchRow(
                    label = stringResource(R.string.miuix_keep_editor),
                    checked = keepEditor,
                ) {
                    keepEditor = it
                    session.saveKeepLineEditor(it)
                }
                Text(
                    text = stringResource(R.string.miuix_keep_editor_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                // ---- 蓝牙设备列表过滤（用户 2026-10-04 要的两个开关）----
                SwitchRow(
                    label = stringResource(R.string.miuix_hide_audio),
                    checked = hideAudio,
                ) {
                    hideAudio = it
                    session.saveHideAudio(it)
                }
                Text(
                    text = stringResource(R.string.miuix_hide_audio_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                SwitchRow(
                    label = stringResource(R.string.miuix_hide_unnamed),
                    checked = hideUnnamed,
                ) {
                    hideUnnamed = it
                    session.saveHideUnnamed(it)
                }
                Text(
                    text = stringResource(R.string.miuix_hide_unnamed_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                // ★ 会话/历史（2026-10-06）：重连后自动附回上次那个会话 ✓
                //   默认开 ✓ —— 远端 shell 退出会触发自动重连 ✓ 每次都从头开一个干净会话
                //   反而更烦 ✓（用户要的正是"重连后默认自动附回上次会话"✓）
                SwitchRow(
                    label = stringResource(R.string.sess_auto_attach),
                    checked = autoAttach,
                ) {
                    autoAttach = it
                    session.saveAutoAttachSession(it)
                }
                Text(
                    text = stringResource(R.string.sess_auto_attach_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                // ---- 文件传输通道（用户 2026-10-04 要的：传输通道也可选）----
                // 复用"字号选择"那一排的写法（Box + weight + 选中底色 ✓）—— 不引入新组件 ✓
                InfoRow(
                    label = stringResource(R.string.miuix_xfer_channel),
                    value = when (session.xferChannel) {
                        TransportChoice.WIFI_ONLY -> stringResource(R.string.miuix_xfer_wifi)
                        TransportChoice.BT_ONLY -> stringResource(R.string.miuix_xfer_bt)
                        TransportChoice.AUTO -> stringResource(R.string.miuix_xfer_auto)
                    },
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
                LabeledNumber(
                    label = stringResource(R.string.miuix_timeout_default),
                    value = timeoutText,
                    hint = stringResource(R.string.miuix_timeout_why),
                    onValue = {
                        timeoutText = it
                        session.saveTimeoutDefault(it.toIntOrNull() ?: 0)
                    },
                )
                // ★ 用户第 80 轮要求：把原客户端的「允许 token 为空」加回来 ✓
                // （默认关 = 空 token 点连接先提醒，理由写在 loadAllowEmptyToken 的注释里 ✓）
                SwitchRow(
                    label = stringResource(R.string.miuix_allow_empty_token),
                    checked = allowEmptyToken,
                ) {
                    allowEmptyToken = it
                    session.saveAllowEmptyToken(it)
                }
                Text(
                    text = stringResource(R.string.miuix_allow_empty_token_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }

            // ---- 界面 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_ui))
            Card {
                InfoRow(
                    label = stringResource(R.string.miuix_terminal_font),
                    value = "${textSize.toInt()} px",
                )
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    // 缩放是终端页捏合的同一份设置：这里给个精确入口
                    listOf(20f, 24f, 30f, 36f, 44f, 56f).forEach { px ->
                        Box(
                            Modifier
                                .weight(1f)
                                .height(36.dp)
                                .background(
                                    if (px == textSize) MiuixTheme.colorScheme.primary else Color(0x14808080),
                                    RoundedCornerShape(9.dp),
                                )
                                .clickable {
                                    textSize = px
                                    session.setZoomTextSize(px)
                                    session.terminal?.setTextSize(px)
                                },
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                "${px.toInt()}",
                                style = MiuixTheme.textStyles.footnote2,
                                color = if (px == textSize) Color.White else MiuixTheme.colorScheme.onSurface,
                            )
                        }
                    }
                }
                Text(
                    text = stringResource(R.string.miuix_font_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }

            // ---- 关于 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_about))
            Card {
                InfoRow(
                    label = stringResource(R.string.miuix_version),
                    value = appVersion(context),
                )
                InfoRow(
                    label = stringResource(R.string.miuix_protocol),
                    value = "v" + runCatching { BshNative.nativeProtocolVersion() }.getOrDefault(0),
                )
                // 许可声明随 APK 分发（第三方许可是硬要求，不是可选项）
                ActionRow(stringResource(R.string.miuix_licenses), enabled = true) { showing = "oss" }
                ActionRow(stringResource(R.string.miuix_license_self), enabled = true) { showing = "LICENSE" }
                ActionRow(stringResource(R.string.miuix_notice), enabled = true) { showing = "NOTICE.md" }
            }

            // ---- 权限（用户要求：列全 + 挪到最下面）----
            // 清单与 `AndroidManifest.xml` **逐条对应** ✓（用 python 把 manifest 里的
            // `uses-permission` 抓出来核过 ✓ 不是凭印象写的 ✓）
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_permission))
            Card {
                // 1) 蓝牙：连执行端必须
                PermInfoRow(
                    context,
                    stringResource(R.string.miuix_perm_bt),
                    listOf(
                        android.Manifest.permission.BLUETOOTH_CONNECT,
                        android.Manifest.permission.BLUETOOTH_SCAN,
                    ),
                )
                // 2) 网络：WiFi/TCP 链路
                PermInfoRow(
                    context,
                    stringResource(R.string.miuix_perm_net),
                    listOf(
                        android.Manifest.permission.INTERNET,
                        android.Manifest.permission.ACCESS_NETWORK_STATE,
                        android.Manifest.permission.ACCESS_WIFI_STATE,
                    ),
                )
                // 3) 存储（读文件 / 写目录）：按系统版本取用，所以并列列出
                PermInfoRow(
                    context,
                    stringResource(R.string.miuix_perm_storage),
                    buildList {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                            add(android.Manifest.permission.READ_MEDIA_IMAGES)
                            add(android.Manifest.permission.READ_MEDIA_VIDEO)
                            add(android.Manifest.permission.READ_MEDIA_AUDIO)
                        } else {
                            add(android.Manifest.permission.READ_EXTERNAL_STORAGE)
                            if (Build.VERSION.SDK_INT <= Build.VERSION_CODES.Q) {
                                add(android.Manifest.permission.WRITE_EXTERNAL_STORAGE)
                            }
                        }
                    },
                    requestable = true,
                )
                // 4) 「所有文件访问」（特殊权限，得跳到系统设置页给）
                val grantedAll = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) hasAllFiles else true
                InfoRow(
                    label = stringResource(R.string.miuix_storage_title),
                    value = stringResource(
                        if (grantedAll) R.string.miuix_granted else R.string.miuix_not_granted,
                    ),
                    valueColor = if (grantedAll) MiuixTheme.colorScheme.primary else Color(0xFFD9534F),
                )
                Text(
                    text = stringResource(R.string.miuix_storage_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
                if (!grantedAll) {
                    ActionRow(stringResource(R.string.miuix_storage_request), enabled = true) {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                            // 两个 Intent 都要试：有些 ROM 只认通用的那个
                            val ok = runCatching {
                                context.startActivity(
                                    Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
                                        .setData(Uri.parse("package:${context.packageName}")),
                                )
                            }.isSuccess
                            if (!ok) {
                                runCatching {
                                    context.startActivity(
                                        Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
                                    )
                                }
                            }
                        } else {
                            legacyPermission.launch(
                                arrayOf(
                                    android.Manifest.permission.READ_EXTERNAL_STORAGE,
                                    android.Manifest.permission.WRITE_EXTERNAL_STORAGE,
                                ),
                            )
                        }
                    }
                    ActionRow(stringResource(R.string.miuix_recheck), enabled = true) {
                        hasAllFiles = hasAllFilesAccess(context)
                    }
                }
                // 5) Shizuku：可选，状态由 Shizuku 自己管，这里只说明
                InfoRow(
                    label = stringResource(R.string.miuix_perm_shizuku),
                    value = stringResource(R.string.miuix_perm_optional),
                )
                Text(
                    text = stringResource(R.string.miuix_perm_shizuku_why),
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 2.dp),
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }

            Spacer(Modifier.height(20.dp))
        }
    }

        // ★ 许可页：盖在设置页上，淡入 + 轻微侧移 ✓（用户 2026-10-04 要的动画）
        // 用 `lastShown` 而不是 `showing` ✗ —— 退出动画播放期间 `showing` 已经是 null 了 ✓
        // 背景必须**不透明** ✓ 否则设置页的内容会透出来 ✓
        // ★ 时长改从 Motion 取（唯一出处 ✓）：进场 standard 档、退场 fast 档，
        //   enter / exit 的结构与偏移（it / 8）保持原样 ✓
        AnimatedVisibility(
            visible = showing != null,
            enter = fadeIn(standardTween()) + slideInHorizontally(standardTween()) { it / 8 },
            exit = fadeOut(fastTween()) + slideOutHorizontally(fastTween()) { it / 8 },
        ) {
            Box(
                Modifier
                    .fillMaxSize()
                    .background(MiuixTheme.colorScheme.surface),
            ) {
                LicenseScreen(name = lastShown, onClose = { showing = null })
            }
        }
    }
}

/** 全文显示一个随包分发的声明文件。 */
@Composable
private fun LicenseScreen(name: String, onClose: () -> Unit) {
    val context = LocalContext.current
    val body = remember(name) {
        runCatching {
            val file = if (name == "oss") "oss-licenses.txt" else name
            context.assets.open(file).bufferedReader().use { it.readText() }
        }.getOrElse { "读取失败：" + (it.message ?: it.javaClass.simpleName) }
    }
    Column(Modifier.fillMaxSize()) {
        SmallTopAppBar(
            title = if (name == "oss") {
                stringResource(R.string.miuix_licenses)
            } else {
                name
            },
            actions = {
                Text(
                    stringResource(R.string.browse_close),
                    modifier = Modifier.clickable(onClick = onClose).padding(horizontal = 12.dp),
                    style = MiuixTheme.textStyles.button,
                )
            },
        )
        Column(
            Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(12.dp),
        ) {
            Text(
                body,
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.onSurface,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/**
 * Android 11+ 的「所有文件访问」；更早的系统装完即给。
 *
 * `internal` 而不是 `private`：传输页也要用它来决定「要不要提示落点」✗
 * （两处各写一份会撞名 —— 这个错误我刚刚才踩过）。
 */
internal fun hasAllFilesAccess(context: android.content.Context): Boolean =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        runCatching { Environment.isExternalStorageManager() }.getOrDefault(false)
    } else {
        true
    }

/**
 * 版本号。
 *
 * 不用 `BuildConfig`：AGP 9 起 `buildFeatures.buildConfig` 默认是关的 ✗，
 * 为一个字符串去打开它不划算。直接从 packageManager 读 versionName 更省事，
 * 而且读到的就是**装机的那一份**（含 `-m` 后缀）。
 */
private fun appVersion(context: android.content.Context): String = runCatching {
    context.packageManager.getPackageInfo(context.packageName, 0).versionName ?: "?"
}.getOrDefault("?")

/**
 * 一行权限状态。
 *
 * `perms` 里**全部**授予才算"已授权" ✓ —— 蓝牙那种要给两个权限的，只给一个等于没给 ✓
 * `requestable` 为真且没授权时给一颗「去授权」（点它就弹系统权限框 ✓），
 * 否则只显示状态 ✓（安装时授予的那种没有可交互的东西 ✓）
 */
@Composable
private fun PermInfoRow(
    context: android.content.Context,
    label: String,
    perms: List<String>,
    requestable: Boolean = false,
) {
    // 哪些权限在当前系统上**真的存在** ✓ —— 未被采用的不算"未授权" ✗
    // （例：Android 13 上根本没有 READ_EXTERNAL_STORAGE ✓ 硬算会让界面永远红着 ✓）
    val applicable = perms.filter {
        runCatching { context.packageManager.getPermissionInfo(it, 0) }.isSuccess
    }
    val ok = applicable.isEmpty() || applicable.all {
        context.checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED
    }
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 9.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            Modifier.weight(1f),
            style = MiuixTheme.textStyles.body2,
            color = MiuixTheme.colorScheme.onSurface,
        )
        if (ok) {
            Text(
                // 安装时就有的（INTERNET 那类）跟运行时授权的**说法要分开** ✓
                // 都写"已授权"会让用户以为"我什么时候给过？" ✗
                stringResource(
                    if (requestable) R.string.miuix_granted else R.string.miuix_perm_install_time,
                ),
                style = MiuixTheme.textStyles.footnote2,
                color = MiuixTheme.colorScheme.primary,
            )
        } else {
            Text(
                stringResource(R.string.miuix_not_granted),
                style = MiuixTheme.textStyles.footnote2,
                color = Color(0xFFD9534F),
            )
            if (requestable) {
                Spacer(Modifier.width(8.dp))
                // 内联一颗小按钮：`SmallButton` 是别的页面文件里的 **private** 函数 ✗
                // （同包也不能跨文件用 ✓ 编译会说 "it is private in file" ✓）
                Box(
                    Modifier
                        .clickable {
                            runCatching {
                                context.startActivity(
                                    Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS)
                                        .setData(Uri.parse("package:${context.packageName}")),
                                )
                            }
                        }
                        .background(MiuixTheme.colorScheme.primary, RoundedCornerShape(14.dp))
                        .padding(horizontal = 12.dp, vertical = 5.dp),
                ) {
                    Text(
                        stringResource(R.string.miuix_perm_grant),
                        style = MiuixTheme.textStyles.footnote2,
                        color = Color.White,
                    )
                }
            }
        }
    }
}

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
private fun InfoRow(label: String, value: String, valueColor: Color? = null) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 9.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            Modifier.weight(1f),
            style = MiuixTheme.textStyles.body2,
            color = MiuixTheme.colorScheme.onSurface,
        )
        Text(
            value.ifBlank { "—" },
            style = MiuixTheme.textStyles.footnote2,
            color = valueColor ?: MiuixTheme.colorScheme.onSurfaceVariantSummary,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun ActionRow(label: String, enabled: Boolean = false, onClick: () -> Unit = {}) {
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
        if (enabled) {
            Text("›", style = MiuixTheme.textStyles.footnote2, color = MiuixTheme.colorScheme.onSurfaceVariantSummary)
        }
    }
}

@Composable
private fun SwitchRow(label: String, checked: Boolean, onToggle: (Boolean) -> Unit) {
    Row(
        Modifier
            .fillMaxWidth()
            .clickable { onToggle(!checked) }
            .padding(horizontal = 12.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            label,
            Modifier.weight(1f),
            style = MiuixTheme.textStyles.body2,
            color = MiuixTheme.colorScheme.onSurface,
        )
        Text(
            text = if (checked) stringResource(R.string.miuix_on) else stringResource(R.string.miuix_off),
            style = MiuixTheme.textStyles.footnote2,
            color = if (checked) MiuixTheme.colorScheme.primary else MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
    }
}

@Composable
private fun LabeledNumber(label: String, value: String, hint: String, onValue: (String) -> Unit) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp)) {
        Text(label, style = MiuixTheme.textStyles.body2, color = MiuixTheme.colorScheme.onSurface)
        Spacer(Modifier.height(4.dp))
        Box(
            Modifier
                .fillMaxWidth()
                .height(44.dp)
                .background(Color(0x14808080), RoundedCornerShape(10.dp))
                .padding(horizontal = 8.dp),
            contentAlignment = Alignment.CenterStart,
        ) {
            // 只有**真的空**才显示提示。
            //
            // 原来写的是 `value.isEmpty() || value == "0"` ✗ —— 而 0 在协议里是个**有效值**
            // （0 = 用服务端默认），于是提示文字和输入框里的 "0" 叠在一起，看着像乱码。
            if (value.isEmpty()) {
                Text(hint, style = MiuixTheme.textStyles.footnote2, color = Color(0xFF909090))
            }
            androidx.compose.foundation.text.BasicTextField(
                value = value,
                onValueChange = onValue,
                singleLine = true,
                textStyle = androidx.compose.ui.text.TextStyle(
                    fontSize = 14.sp,
                    color = MiuixTheme.colorScheme.onSurface,
                ),
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}
