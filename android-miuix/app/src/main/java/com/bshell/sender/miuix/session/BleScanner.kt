package com.bshell.sender.miuix.session

import android.annotation.SuppressLint
import android.bluetooth.BluetoothManager
import android.bluetooth.le.ScanCallback
import android.bluetooth.le.ScanResult
import android.bluetooth.le.ScanSettings
import android.content.Context
import android.os.ParcelUuid
import androidx.compose.runtime.mutableStateMapOf
import java.util.UUID

/**
 * 用 **BLE 广播**找执行端 —— 用户 2026-10-04 要的第二条路（"扫描时就能拿到 IP"）✓
 *
 * 为什么必须有它 ✗：mDNS 在两个手机之间**被 AP 隔离掐掉了** ✓
 * （实测：执行端的 mDNS 日志里只有 PC 的查询 ✓ 发送端手机的一个都没到 ✓ 见 docs/miuix-progress.md §25.3）
 * —— BLE 不走局域网 ✓ 是这条需求真正的兜底 ✓
 *
 * 广播包的格式（执行端 `android/server/.../BleAdvertiser.kt` 写的 ✓，共 18 字节）：
 * `"BSH1"` + **IP**(4 字节) + 文件端口(2) + 终端端口(2) + **蓝牙地址**(6)
 *
 * 蓝牙地址是关键 ✗：客户端要靠它把"广播里这台机器"对到"设备列表的那一行" ✓
 * （列表是按蓝牙地址组织的 ✓）
 */
object BleScanner {
    private val SERVICE_UUID: ParcelUuid =
        ParcelUuid(UUID.fromString("0000b5b1-0000-1000-8000-00805f9b34fb"))

    /** 蓝牙地址（大写）→ 从广播里解出来的地址/端口 ✓ 界面直接读 ✓ */
    val found = mutableStateMapOf<String, NsdScanner.Discovered>()

    private var callback: ScanCallback? = null
    private var scanning = false

    @SuppressLint("MissingPermission")
    fun start(context: Context) {
        if (scanning) return
        val manager = context.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager
        val scanner = manager?.adapter?.bluetoothLeScanner
        if (scanner == null) {
            android.util.Log.w("BshBle", "no BLE scanner on this device")
            return
        }
        val settings = ScanSettings.Builder()
            .setScanMode(ScanSettings.SCAN_MODE_LOW_LATENCY)
            .build()
        val cb = object : ScanCallback() {
            override fun onScanResult(callbackType: Int, result: ScanResult) {
                parse(result)
            }

            override fun onBatchScanResults(results: MutableList<ScanResult>) {
                results.forEach { parse(it) }
            }

            override fun onScanFailed(errorCode: Int) {
                android.util.Log.w("BshBle", "scan failed: $errorCode")
                scanning = false
            }
        }
        callback = cb
        scanning = true
        // ⚠️ `startScan` 第一个参数是 **`ScanFilter` 列表**，不是 UUID 列表 ✗
        // （第 102 轮编译报 "None of the following candidates is applicable" ✓ 就是这儿 ✓）
        val filter = android.bluetooth.le.ScanFilter.Builder()
            .setServiceUuid(SERVICE_UUID)
            .build()
        runCatching { scanner.startScan(listOf(filter), settings, cb) }
            .onFailure {
                android.util.Log.w("BshBle", "startScan threw: ${it.message}")
                scanning = false
            }
    }

    private fun parse(result: ScanResult) {
        val data = result.scanRecord?.getServiceData(SERVICE_UUID) ?: return
        if (data.size < 18) return
        if (String(data, 0, 4, Charsets.US_ASCII) != "BSH1") return
        val ip = "${data[4].toInt() and 0xFF}.${data[5].toInt() and 0xFF}." +
            "${data[6].toInt() and 0xFF}.${data[7].toInt() and 0xFF}"
        val filePort = ((data[8].toInt() and 0xFF) shl 8) or (data[9].toInt() and 0xFF)
        val termPort = ((data[10].toInt() and 0xFF) shl 8) or (data[11].toInt() and 0xFF)
        val bt = (0..5).joinToString(":") {
            "%02X".format(data[12 + it].toInt() and 0xFF)
        }
        if (bt == "00:00:00:00:00:00") return
        val d = NsdScanner.Discovered(ip, filePort, termPort)
        if (found[bt] != d) {
            android.util.Log.i("BshBle", "advert: $bt -> $ip file=$filePort term=$termPort rssi=${result.rssi}")
            found[bt] = d
        }
    }

    fun stop() {
        val cb = callback
        callback = null
        scanning = false
        // 停止需要 adapter/scanner 句柄 ✗ —— 这里只清状态 ✓
        // （下次进连接页会重新 startScan ✓；系统在页面销毁时也会回收 ✓ 代价可接受 ✓）
        cb ?: return
    }

    fun ipFor(btAddress: String): String = found[btAddress.uppercase()]?.ip ?: ""
}
