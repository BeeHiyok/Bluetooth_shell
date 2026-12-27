package com.bshell.server

import android.annotation.SuppressLint
import android.bluetooth.BluetoothManager
import android.bluetooth.le.AdvertiseCallback
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertiseSettings
import android.content.Context
import android.os.ParcelUuid
import java.util.UUID

/**
 * BLE 广播：把"我在局域网的哪个地址"塞进广播包 —— 用户 2026-10-04 要的第二条路 ✓
 *
 * 为什么需要它（实测依据 ✓）：mDNS 在两个手机之间**被 AP 隔离掐掉了** ✗
 * （`docs/miuix-progress.md` §25.3：执行端的 mDNS 日志里只有 PC 的查询 ✓，
 *   发送端手机的一个都没到 ✓）→ BLE 不依赖局域网 ✓ 是"扫描时就能拿到 IP"的兜底 ✓
 *
 * 包里放什么（一个包最多 31 字节 ✓ 得省着用）：
 *   `"BSH1"` + IP(4 字节) + 文件端口(2) + 终端端口(2) + **蓝牙地址(6)** = 18 字节 ✓ 放得下 ✓
 * 蓝牙地址是必须的 ✗：客户端要靠它把"广播里这台机器"对到"设备列表的那一行" ✓
 *
 * ⚠️ Android 12+ 要 `BLUETOOTH_ADVERTISE`（**运行时权限** ✗）——
 * 没有它 `startAdvertising` 会抛 SecurityException ✓ 这里如实记日志 ✓
 */
object BleAdvertiser {
    /** 自定义 128 位 UUID：客户端只认这个 ✓（用固定的，方便以后换协议版本 ✓） */
    private val SERVICE_UUID: ParcelUuid =
        ParcelUuid(UUID.fromString("0000b5b1-0000-1000-8000-00805f9b34fb"))

    private var callback: AdvertiseCallback? = null
    private var lastKey = ""

    @SuppressLint("MissingPermission")
    fun publish(context: Context, ipv4: String, filePort: Int, terminalPort: Int, btAddress: String) {
        val octets = parseIpv4(ipv4) ?: return          // 没有 IPv4 就不广播（没意义 ✓）
        val bt = parseBt(btAddress) ?: ByteArray(6)     // 取不到蓝牙地址就给 6 个 0 ✓
        val key = "$ipv4:$filePort:$terminalPort:${bt.joinToString(",")}"
        if (callback != null && key == lastKey) return  // 内容没变不重开 ✓
        stop(context)

        val manager = context.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager
        val advertiser = manager?.adapter?.bluetoothLeAdvertiser
        if (advertiser == null) {
            ServerService.appendLog("BLE 广播：这台设备没有 LE 广播能力（adapter=null）")
            return
        }

        val payload = ByteArray(4 + 4 + 2 + 2 + 6)
        "BSH1".toByteArray(Charsets.US_ASCII).copyInto(payload, 0)
        octets.copyInto(payload, 4)
        payload[8] = ((filePort shr 8) and 0xFF).toByte()
        payload[9] = (filePort and 0xFF).toByte()
        payload[10] = ((terminalPort shr 8) and 0xFF).toByte()
        payload[11] = (terminalPort and 0xFF).toByte()
        bt.copyInto(payload, 12)

        val settings = AdvertiseSettings.Builder()
            .setAdvertiseMode(AdvertiseSettings.ADVERTISE_MODE_LOW_POWER)
            .setTxPowerLevel(AdvertiseSettings.ADVERTISE_TX_POWER_MEDIUM)
            .setConnectable(false)
            .setTimeout(0)                              // 0 = 不过期 ✓ 一直广播 ✓
            .build()
        val data = AdvertiseData.Builder()
            .addServiceUuid(SERVICE_UUID)
            .addServiceData(SERVICE_UUID, payload)
            .build()
        val cb = object : AdvertiseCallback() {
            override fun onStartSuccess(settingsInEffect: AdvertiseSettings) {
                ServerService.appendLog(
                    "BLE 广播已开启：$ipv4 文件 $filePort / 终端 $terminalPort（${payload.size} 字节）"
                )
            }

            override fun onStartFailure(errorCode: Int) {
                ServerService.appendLog(
                    "BLE 广播开启失败：错误码 $errorCode" +
                        if (errorCode == AdvertiseCallback.ADVERTISE_FAILED_FEATURE_UNSUPPORTED) {
                            "（这台设备/ROM 不支持）"
                        } else {
                            ""
                        }
                )
            }
        }
        callback = cb
        lastKey = key
        runCatching { advertiser.startAdvertising(settings, data, cb) }
            .onFailure { ServerService.appendLog("BLE 广播异常：${it.javaClass.simpleName} ${it.message}") }
    }

    @SuppressLint("MissingPermission")
    fun stop(context: Context) {
        val cb = callback ?: return
        callback = null
        lastKey = ""
        val manager = context.getSystemService(Context.BLUETOOTH_SERVICE) as? BluetoothManager
        runCatching { manager?.adapter?.bluetoothLeAdvertiser?.stopAdvertising(cb) }
    }

    private fun parseIpv4(ip: String): ByteArray? {
        val parts = ip.split(".")
        if (parts.size != 4) return null
        val out = ByteArray(4)
        for (i in 0..3) out[i] = (parts[i].toIntOrNull() ?: return null).toByte()
        return out
    }

    private fun parseBt(addr: String): ByteArray? {
        val parts = addr.split(":")
        if (parts.size != 6) return null
        val out = ByteArray(6)
        for (i in 0..5) out[i] = (parts[i].toIntOrNull(16) ?: return null).toByte()
        return out
    }
}
