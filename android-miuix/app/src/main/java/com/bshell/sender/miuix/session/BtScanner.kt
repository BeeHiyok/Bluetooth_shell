package com.bshell.sender.miuix.session

import android.Manifest
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothClass
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.util.concurrent.CopyOnWriteArrayList

/**
 * 蓝牙设备发现 / 配对。
 *
 * 从 463 行的连接页里单独拆出来，因为这一块**全是平台侧的坑**，和 UI 无关：
 *
 * 1. **广播接收器必须用 `RECEIVER_EXPORTED` 注册** —— 这些广播是
 *    `com.android.bluetooth` 那个进程发的，用 `NOT_EXPORTED` 会被系统直接挡掉。
 *    症状特别误导：扫描能启动，但**永远收不到「扫描完成」**（原版踩过）。
 * 2. **建链前要 `cancelDiscovery()`** —— 设备发现会严重拖慢 RFCOMM 连接，
 *    甚至让连接直接失败（原版注释）。
 * 3. **未配对设备走不安全通道直连**，失败才回退到配对流程 ——
 *    无头执行端（电视盒子、车机、开发板）上**没人能点配对确认框**，
 *    走安全通道等于永远连不上。认证由协议里的 token 兜着。
 * 4. Android 12 起蓝牙也是运行时权限，`BluetoothDevice.name` 没权限会抛，
 *    所以每处都 `runCatching` 兜住。
 */
class BtScanner(private val context: Context) {

    /** 已配对设备（含系统里配好的耳机之类，UI 侧再过滤）。 */
    var bonded by mutableStateOf<List<BluetoothDevice>>(emptyList())
        private set

    /** 扫描到但还没配对的。 */
    var found by mutableStateOf<List<BluetoothDevice>>(emptyList())
        private set

    /** 正在扫描。 */
    var scanning by mutableStateOf(false)
        private set

    /** 有没有蓝牙权限。没有就不去碰适配器（会抛安全异常）。 */
    var permitted by mutableStateOf(hasPermission())
        private set

    /** 配对成功时回调，调用方据此自动发起连接。 */
    var onBonded: ((BluetoothDevice) -> Unit)? = null

    /** 配对失败/超时（界面要说话，不能静默）。 */
    var onBondFailed: ((String) -> Unit)? = null

    private var registered = false

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
            when (intent?.action) {
                BluetoothDevice.ACTION_FOUND -> {
                    @Suppress("DEPRECATION")
                    val device = intent.getParcelableExtra<BluetoothDevice>(BluetoothDevice.EXTRA_DEVICE)
                    if (device != null && found.none { it.address == device.address }) {
                        found = found + device
                    }
                }
                BluetoothAdapter.ACTION_DISCOVERY_STARTED -> scanning = true
                BluetoothAdapter.ACTION_DISCOVERY_FINISHED -> scanning = false
                BluetoothDevice.ACTION_BOND_STATE_CHANGED -> {
                    @Suppress("DEPRECATION")
                    val device = intent.getParcelableExtra<BluetoothDevice>(BluetoothDevice.EXTRA_DEVICE)
                    val state = intent.getIntExtra(BluetoothDevice.EXTRA_BOND_STATE, BluetoothDevice.BOND_NONE)
                    when {
                        state == BluetoothDevice.BOND_BONDED && device != null -> {
                            refreshBonded()
                            found = found.filterNot { it.address == device.address }
                            onBonded?.invoke(device)
                        }
                        state == BluetoothDevice.BOND_NONE && device != null && pendingBond == device.address -> {
                            pendingBond = null
                            onBondFailed?.invoke(device.address)
                        }
                    }
                }
            }
        }
    }

    /** 正在等配对结果的设备。用来区分「配对失败」和「别的设备掉了」。 */
    private var pendingBond: String? = null

    private fun adapter(): BluetoothAdapter? =
        (context.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager)?.adapter

    private fun hasPermission(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return context.checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED
    }

    fun refreshPermission() {
        permitted = hasPermission()
    }

    fun refreshBonded() {
        // ★ 顺手把**局域网发现**开起来（用户 2026-10-04 要的"扫描时就能拿到 IP"）✓
        // 连接页一进来就会调 `refreshBonded()` ✓ → 一边列蓝牙设备、一边查 mDNS ✓
        // → 设备行右边能直接显示执行端的 IP ✓（不用先连一次 ✓）
        // 放这里而不是放 Compose 的 DisposableEffect：那边第 97 轮编译不过 ✗
        // （报 "Cannot infer type for type parameter 'C'/'R'" ✓）这里是纯 Kotlin，稳 ✓
        NsdScanner.start(context)
        // ★ 同时开 **BLE 扫描**（用户要的两条路都做 ✓）
        // mDNS 被 AP 隔离掐掉时，这条还能拿到 IP ✓（实测依据见 docs/miuix-progress.md §25.3）
        BleScanner.start(context)
        permitted = hasPermission()
        if (!permitted) {
            bonded = emptyList()
            return
        }
        bonded = runCatching { adapter()?.bondedDevices?.toList() ?: emptyList() }
            .getOrDefault(emptyList())
    }

    /** 开始扫描。会先把旧的扫描停掉（重复 startDiscovery 会静默失败）。 */
    fun startScan() {
        permitted = hasPermission()
        if (!permitted) return
        register()
        val a = adapter() ?: return
        runCatching {
            if (a.isDiscovering) a.cancelDiscovery()
            found = emptyList()
            a.startDiscovery()
            scanning = true
        }.onFailure { scanning = false }
    }

    fun stopScan() {
        runCatching { adapter()?.cancelDiscovery() }
        scanning = false
    }

    /** 建链之前一定要调：发现过程会让 RFCOMM 连接变慢甚至失败。 */
    fun cancelDiscovery() {
        runCatching { adapter()?.cancelDiscovery() }
        scanning = false
    }

    /** 发起配对。结果通过 [onBonded] / [onBondFailed] 回来。 */
    fun bond(device: BluetoothDevice) {
        if (!permitted) return
        pendingBond = device.address
        val ok = runCatching { device.createBond() }.getOrDefault(false)
        if (!ok) {
            pendingBond = null
            onBondFailed?.invoke(device.address)
        }
    }

    private fun register() {
        if (registered) return
        val filter = IntentFilter().apply {
            addAction(BluetoothDevice.ACTION_FOUND)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_STARTED)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_FINISHED)
            addAction(BluetoothDevice.ACTION_BOND_STATE_CHANGED)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            // **必须 EXPORTED**：这些广播由 com.android.bluetooth 进程发出，
            // NOT_EXPORTED 会被系统挡掉，表现为「扫描启动了但永远收不到完成」。
            context.registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            context.registerReceiver(receiver, filter)
        }
        registered = true
    }

    /** 界面离开时要调（`DisposableEffect` 的 onDispose）。 */
    fun release() {
        stopScan()
        // 局域网发现也一起停 ✓（发现很费电，不能常驻 ✓）
        NsdScanner.stop()
        if (registered) {
            runCatching { context.unregisterReceiver(receiver) }
            registered = false
        }
    }

    companion object {
        /** 耳机 / 音箱 / 车载不可能是执行端，藏起来免得选错。 */
        fun isAudio(device: BluetoothDevice): Boolean = runCatching {
            device.bluetoothClass?.majorDeviceClass == BluetoothClass.Device.Major.AUDIO_VIDEO
        }.getOrDefault(false)

        /** 这台设备**有没有名字**（没名字时列表里只能显示地址 ✓ 那种行看着像乱码 ✓）。 */
        fun hasName(device: BluetoothDevice): Boolean = runCatching {
            !device.name.isNullOrBlank()
        }.getOrDefault(false)

        fun displayName(device: BluetoothDevice): String = runCatching {
            device.name?.takeIf { it.isNotBlank() } ?: device.address
        }.getOrDefault(device.address)
    }
}
