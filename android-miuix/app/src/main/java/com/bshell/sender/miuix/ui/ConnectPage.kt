package com.bshell.sender.miuix.ui

import android.Manifest
import android.bluetooth.BluetoothClass
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.content.Context
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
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
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.bshell.sender.R
import com.bshell.sender.miuix.session.BleScanner
import com.bshell.sender.miuix.session.BtScanner
import com.bshell.sender.miuix.session.NsdScanner
import com.bshell.sender.miuix.session.TerminalSession
import com.bshell.sender.miuix.session.TransportChoice
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.theme.MiuixTheme

/**
 * 第 ① 栏：连接设置。对应原版主界面那一片控件（设备下拉 / 扫描 / 手动 IP /
 * 传输方式 / 执行身份 / token / 连接按钮 / 状态行）。
 *
 * **与原版一致的三条语义**（都不是随便定的，改动前请看 docs/miuix-ui-plan.md §3）：
 *
 * 1. **下拉第一条是「手动输入 IP」** —— 原版就是这么排的，而且所有取选中项的
 *    地方都要 `position - 1`。这里用显式的 `selection` 表示选中项，不再靠下标，
 *    从结构上避开那个错位坑。
 * 2. **选不出的链路要明说，不能偷偷换**：选「只用 WiFi」但地址空着就报错，
 *    不退回蓝牙（用户会以为自己走的是 WiFi）。
 * 3. **身份下拉会「打开看一眼」也回调**：所以只有真的变了才下发，
 *    否则服务端会重启常驻解释器，把用户 shell 里的 cd / 变量清空。
 *
 * 阶段 2 先做「已配对设备 + 手动 IP」；**扫描附近未配对设备**放到阶段 5
 * （要动态注册广播接收器 + 运行时权限，单独一轮做更稳）。
 */
@Composable
fun ConnectPage(session: TerminalSession) {
    val context = LocalContext.current

    // 设备发现 / 配对全部交给 BtScanner（平台侧的坑都在那个文件里）。
    // remember 住它：重组不应该把广播接收器重新注册一遍。
    val scanner = remember { BtScanner(context) }
    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) {
        scanner.refreshPermission()
        scanner.refreshBonded()
    }

    // 选中项：null = 手动输入 IP（第一条）；否则是一台设备
    var selected by remember { mutableStateOf<BluetoothDevice?>(null) }
    var expanded by remember { mutableStateOf(false) }

    // 进页面时：刷新已配对列表，并**恢复上次用过的那台设备**。
    // 只按地址找不到（安卓会随机化蓝牙地址），所以退而用名字 ——
    // 只认地址的话会悄悄退回列表第一项，原版实测连到了耳机上。
    LaunchedEffect(Unit) {
        scanner.refreshBonded()
        val addr = session.loadDeviceAddress()
        val name = session.loadDeviceName()
        val match = scanner.bonded.firstOrNull { it.address == addr }
            ?: scanner.bonded.firstOrNull { BtScanner.displayName(it) == name }
        if (match != null) selected = match
    }

    // 配对成功 → 自动接上（原版就是这个行为）
    // ⚠️ 第 97 轮想把 `NsdScanner.start(context)` 塞进这个 DisposableEffect ✗
    // 编译器报 "Cannot infer type for type parameter 'C'/'R'"（ConnectPage.kt:455 ✓）
    // —— 先原样退回来 ✓ 保持可编译 ✓；NSD 的启动位置换下一轮再定（放到 BtScanner 的
    // 生命周期里更自然 ✓：进连接页扫蓝牙时顺手查局域网 ✓ 离开就停 ✓）
    DisposableEffect(Unit) {
        scanner.onBonded = { device ->
            selected = device
            session.saveDevice(device.address, BtScanner.displayName(device))
        }
        scanner.onBondFailed = { addr -> session.notifyBondFailed(addr) }
        onDispose { scanner.release() }
    }

    var wifiHost by remember { mutableStateOf(session.loadWifiHost()) }
    var token by remember { mutableStateOf(session.loadToken()) }
    var choice by remember { mutableStateOf(session.loadTransport()) }
    var elevate by remember { mutableStateOf(session.loadElevate()) }
    // 已经下发过的身份。用它做去重，避免「打开下拉框看一眼」就重启解释器。
    var sentElevate by remember { mutableStateOf(elevate) }

    // ★ 设备列表的两个过滤开关（用户 2026-10-04 要的）✓
    // 每**次重组都重新读** ✓ —— 用户在设置页改完、切回本页就会立刻生效 ✓
    // （原来"藏耳机"是写死的 ✓ 现在默认值仍是开 ✓ 行为不变 ✓）
    val hideAudio = session.loadHideAudio()
    val hideUnnamed = session.loadHideUnnamed()
    fun visibleDevice(device: android.bluetooth.BluetoothDevice): Boolean {
        if (hideAudio && BtScanner.isAudio(device)) return false
        if (hideUnnamed && !BtScanner.hasName(device)) return false
        return true
    }

    val port = remember { session.loadWifiPort() }

    Column(Modifier.fillMaxSize()) {
        Spacer(Modifier.windowInsetsTopHeight(WindowInsets.statusBars))

        Column(
            Modifier
                .weight(1f)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 12.dp),
        ) {
            // ---- 目标 ----
            SectionTitle(stringResource(R.string.miuix_section_target))
            Card {
                // 第一条：手动输入 IP（恒存在，排在最前）
                PickerRow(
                    title = stringResource(R.string.device_manual_ip),
                    subtitle = if (wifiHost.isEmpty()) {
                        stringResource(R.string.device_manual_hint)
                    } else {
                        wifiHost
                    },
                    selected = selected == null,
                    onClick = {
                        selected = null
                        expanded = !expanded
                    },
                )
                if (!scanner.permitted) {
                    HintRow(
                        stringResource(R.string.miuix_bt_permission),
                        action = stringResource(R.string.miuix_grant),
                    ) {
                        permissionLauncher.launch(btPermissions())
                    }
                }
                // 已配对设备。耳机 / 音箱 / 车载按设置页的开关过滤（默认藏起来 ✓），
                // 混在列表里只会让人选错。
                scanner.bonded
                    .filter { visibleDevice(it) }
                    .forEach { device ->
                        DeviceRow(device, selected, session) {
                            selected = it
                            scanner.cancelDiscovery()
                        }
                    }

                // 扫描附近未配对设备。找到的每一台都给「连接」（直连）和「配对」两条路：
                // 无头执行端没人能点配对框，所以直连那一条才是主力（走不安全通道，
                // 认证由协议里的 token 兜着）。
                HintRow(
                    text = if (scanner.scanning) {
                        stringResource(R.string.scanning)
                    } else {
                        stringResource(R.string.miuix_scan_idle)
                    },
                    action = stringResource(
                        if (scanner.scanning) R.string.scan_stop else R.string.scan_start,
                    ),
                ) {
                    if (scanner.scanning) scanner.stopScan() else scanner.startScan()
                }
                scanner.found
                    .filter { visibleDevice(it) }
                    .forEach { device ->
                        DeviceRow(device, selected, session) {
                            selected = it
                            scanner.cancelDiscovery()
                        }
                    }
                if (scanner.bonded.isEmpty() && scanner.found.isEmpty() && !scanner.scanning) {
                    HintRow(stringResource(R.string.miuix_no_bonded))
                }
            }

            // 选的是手动 IP 才显示地址框（原版就是这个行为：选设备时不显示）
            if (selected == null) {
                Spacer(Modifier.height(8.dp))
                Card {
                    LabeledField(
                        label = stringResource(R.string.miuix_host_hint),
                        value = wifiHost,
                        onValueChange = {
                            wifiHost = it
                            session.saveWifiHost(it)
                        },
                        hint = "192.168.1.10",
                    )
                }
            }

            // ---- 链路 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_link))
            Card {
                ChoiceRow(
                    options = listOf(
                        TransportChoice.AUTO to stringResource(R.string.transport_auto_short),
                        TransportChoice.BT_ONLY to stringResource(R.string.transport_bt_short),
                        TransportChoice.WIFI_ONLY to stringResource(R.string.transport_wifi_short),
                    ),
                    current = choice,
                    onSelect = {
                        choice = it
                        session.saveTransport(it)
                    },
                )
            }

            // ---- 执行身份 ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_elevate))
            Card {
                ChoiceRow(
                    options = listOf(
                        0 to stringResource(R.string.elevate_short_none),
                        1 to stringResource(R.string.elevate_short_root),
                        2 to stringResource(R.string.elevate_short_shizuku),
                    ),
                    current = elevate,
                    onSelect = { wanted ->
                        elevate = wanted
                        session.saveElevate(wanted)
                        // 会话中途改身份：**只有真的变了才下发**。
                        // 服务端收到相同的值也会重启解释器，把用户的 cd / 变量清掉。
                        if (wanted != sentElevate && session.connected) {
                            sentElevate = wanted
                            session.setElevate(wanted)
                        }
                    },
                )
            }

            // ---- token ----
            Spacer(Modifier.height(12.dp))
            SectionTitle(stringResource(R.string.miuix_section_token))
            Card {
                LabeledField(
                    label = stringResource(R.string.miuix_token_hint),
                    value = token,
                    onValueChange = {
                        token = it
                        session.saveToken(it)
                    },
                    hint = stringResource(R.string.miuix_token_placeholder),
                )
            }

            Spacer(Modifier.height(16.dp))
        }

        // ---- 状态 ----
        // ⚠️ 这两行原来在**滚动区里面** ✗ —— 第 80 轮实测：一旦页面变长
        // （比如取消选中设备、多出「执行端 IP」那一栏），状态行就被滚出屏幕 ✗
        // 而"token 空着"「链路选错了」这类提醒**恰恰是点完连接要立刻看到的** ✓
        // 所以钉在按钮上方、滚动区外面 ✓
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 4.dp)
                .background(
                    MiuixTheme.colorScheme.surfaceContainer,
                    RoundedCornerShape(10.dp),
                )
                .padding(horizontal = 10.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "●",
                color = if (session.connected) Color(0xFF35B86B) else MiuixTheme.colorScheme.onSurfaceVariantSummary,
                style = MiuixTheme.textStyles.footnote1,
            )
            Text(
                text = session.statusText.ifBlank { stringResource(R.string.miuix_status_idle) },
                modifier = Modifier.padding(start = 8.dp),
                style = MiuixTheme.textStyles.footnote1,
                color = MiuixTheme.colorScheme.onSurface,
                maxLines = 2,
            )
        }
        Spacer(Modifier.height(4.dp))
        Text(
            text = stringResource(
                R.string.protocol_version,
                com.bshell.sender.BshNative.nativeProtocolVersion(),
            ),
            modifier = Modifier.padding(horizontal = 12.dp),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )

        // ---- 连接 / 断开 ----
        Box(
            Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 8.dp)
                .height(46.dp)
                .background(
                    color = Color(0xFF3482FF),
                    shape = RoundedCornerShape(12.dp),
                )
                .clickable {
                    if (session.connected) {
                        session.disconnect()
                    } else if (token.isBlank() && !session.loadAllowEmptyToken()) {
                        // ⚠️ 原客户端有这道闸（`if (!allowEmptyToken() && token.isBlank())`），
                        // 迁移时**丢了** ✗ —— 用户第 80 轮要求加回来 ✓
                        // 空 token 直接连上去，如果执行端设了 token 只会得到"鉴权失败"，
                        // 那句话看不出「是 token 没填」，所以宁可在这里先说清楚 ✓
                        session.note(context.getString(R.string.miuix_token_empty_blocked))
                    } else {
                        // 记下"这台设备这次用的是哪个 IP" ✓ —— 下次在设备行右边就能看到它 ✓
                        // （蓝牙 API 拿不到对端 IP ✗ 只能这样记 ✓ 见 saveDeviceIp 的注释 ✓）
                        selected?.let { device ->
                            if (wifiHost.isNotBlank()) {
                                session.saveDeviceIp(device.address, wifiHost)
                            }
                        }
                        scanner.cancelDiscovery()
                        session.connect(
                            choice = choice,
                            wifiHost = wifiHost,
                            wifiPort = port,
                            btAddress = selected?.address,
                            btName = selected?.let { deviceName(it) } ?: "",
                            token = token,
                            shellMode = session.loadShellDefault(),
                            elevate = elevate,
                        )
                    }
                },
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = stringResource(
                    if (session.connected) R.string.miuix_disconnect else R.string.miuix_connect,
                ),
                color = Color.White,
                style = MiuixTheme.textStyles.button,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 小部件（都用最朴素的 Compose 原语，避免猜 MIUIX 的组件签名）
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
private fun PickerRow(
    title: String,
    subtitle: String,
    selected: Boolean,
    onClick: () -> Unit,
    // ★ 右侧那一列（用户 2026-10-04 要的：设备名右边显示 IP ✓）
    trailing: String = "",
) {
    Row(
        Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(
                text = title,
                // 名字太长就**降一档字号 + 允许两行** ✓（用户要求："太长就缩小字号然后分行显示"）
                // Compose 没有自动缩字 ✗ 这里按长度分档最简单也最可控 ✓
                style = if (title.length > 16) {
                    MiuixTheme.textStyles.footnote1
                } else {
                    MiuixTheme.textStyles.body2
                },
                maxLines = 2,
                color = if (selected) MiuixTheme.colorScheme.primary else MiuixTheme.colorScheme.onSurface,
            )
            if (subtitle.isNotEmpty()) {
                Text(
                    text = subtitle,
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                )
            }
        }
        // IP 用**定宽 + 右对齐**排成一列 ✓
        // 定宽是关键：不定宽的话每行 IP 的起始位置由名字长度决定 ✗ 看着就是"参差不齐" ✓
        Text(
            text = trailing,
            modifier = Modifier.width(132.dp),
            textAlign = TextAlign.End,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
            maxLines = 1,
        )
        if (selected) {
            Text("✓", color = MiuixTheme.colorScheme.primary, style = MiuixTheme.textStyles.body2)
        }
    }
}

/** 设备行的薄封装：选中即记进 prefs（下次启动靠它恢复，见上面的 LaunchedEffect）。 */
@Composable
private fun DeviceRow(
    device: BluetoothDevice,
    selected: BluetoothDevice?,
    session: TerminalSession,
    onSelect: (BluetoothDevice) -> Unit,
) {
    PickerRow(
        title = BtScanner.displayName(device),
        subtitle = device.address,
        // IP 的**优先级**（三条来源 ✓ 用户 2026-10-04 要的"扫描时就能看到"）：
        //   1) BLE 广播刚解出来的 ✓（不走局域网 ✓ 最可靠 ✓）
        //   2) mDNS 刚发现的 ✓（不隔离的网络里最好用 ✓）
        //   3) 上次连过时执行端报上来的 ✓（prefs 里存着 ✓）
        trailing = BleScanner.ipFor(device.address)
            .ifBlank { NsdScanner.ipFor(device.address) }
            .ifBlank { session.loadDeviceIp(device.address) },
        selected = selected?.address == device.address,
        onClick = {
            onSelect(device)
            session.saveDevice(device.address, BtScanner.displayName(device))
        },
    )
}

@Composable
private fun HintRow(text: String, action: String? = null, onAction: (() -> Unit)? = null) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = text,
            modifier = Modifier.weight(1f),
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        if (action != null && onAction != null) {
            Text(
                text = action,
                modifier = Modifier.clickable(onClick = onAction).padding(horizontal = 6.dp),
                style = MiuixTheme.textStyles.footnote1,
                color = MiuixTheme.colorScheme.primary,
            )
        }
    }
}

@Composable
private fun LabeledField(
    label: String,
    value: String,
    onValueChange: (String) -> Unit,
    hint: String,
) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp)) {
        Text(
            text = label,
            style = MiuixTheme.textStyles.footnote2,
            color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
        )
        Spacer(Modifier.height(4.dp))
        Box(
            Modifier
                .fillMaxWidth()
                .height(44.dp)
                .background(Color(0x14808080), RoundedCornerShape(10.dp))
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

/** 一行互斥选项。比下拉框更好按，也顺手避开了「打开下拉框也回调」那个坑。 */
@Composable
private fun <T> ChoiceRow(options: List<Pair<T, String>>, current: T, onSelect: (T) -> Unit) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        options.forEach { (value, label) ->
            val on = value == current
            Box(
                Modifier
                    .weight(1f)
                    .height(42.dp)
                    .background(
                        if (on) MiuixTheme.colorScheme.primary else Color(0x14808080),
                        RoundedCornerShape(9.dp),
                    )
                    .clickable { onSelect(value) },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MiuixTheme.textStyles.footnote2,
                    color = if (on) Color.White else MiuixTheme.colorScheme.onSurface,
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 平台侧的小工具
// ---------------------------------------------------------------------------

/** Android 12 起蓝牙也要运行时权限；11 及以下用老的那两个。 */
private fun btPermissions(): Array<String> =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        arrayOf(Manifest.permission.BLUETOOTH_CONNECT, Manifest.permission.BLUETOOTH_SCAN)
    } else {
        arrayOf(Manifest.permission.BLUETOOTH, Manifest.permission.BLUETOOTH_ADMIN)
    }

/**
 * 是否已拿到蓝牙权限。
 *
 * 为什么不直接用 `ShellLink.hasPermissions()`：那是**实例方法**（声明在 close() 后面），
 * 连接之前根本没有 ShellLink 实例，调不到。判断逻辑和它逐字一致
 * （Android 12 起才需要运行时权限，只看 BLUETOOTH_CONNECT）。
 */
private fun hasBtPermission(context: Context): Boolean {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
    return context.checkSelfPermission(android.Manifest.permission.BLUETOOTH_CONNECT) ==
        android.content.pm.PackageManager.PERMISSION_GRANTED
}

private fun adapter(context: Context) =
    (context.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager)?.adapter

/** 已配对设备。没有权限时返回空列表（界面会显示授权入口）。 */
private fun loadBonded(context: Context): List<BluetoothDevice> = runCatching {
    if (!hasBtPermission(context)) return emptyList()
    adapter(context)?.bondedDevices?.toList() ?: emptyList()
}.getOrDefault(emptyList())

/** 耳机 / 音箱 / 车载不可能是执行端，藏起来免得选错。 */
private fun isAudio(device: BluetoothDevice): Boolean = runCatching {
    device.bluetoothClass?.majorDeviceClass == BluetoothClass.Device.Major.AUDIO_VIDEO
}.getOrDefault(false)

private fun deviceName(device: BluetoothDevice): String = runCatching {
    device.name?.takeIf { it.isNotBlank() } ?: device.address
}.getOrDefault(device.address)
