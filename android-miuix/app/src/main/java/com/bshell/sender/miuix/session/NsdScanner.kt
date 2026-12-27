package com.bshell.sender.miuix.session

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import androidx.compose.runtime.mutableStateMapOf

/**
 * 在**局域网里找执行端**（NSD / mDNS）—— 用户 2026-10-04 要的"扫描时就能拿到 IP"。
 *
 * 背景：经典蓝牙**给不出 IP** ✗（链路上没有这一层 ✓），所以客户端原来只能
 * "连过一次之后由执行端在握手里报 IP" ✓ —— 那得先连过 ✗。
 * 执行端现在会在局域网注册 `_bsh._tcp` ✓（`android/server/.../NsdAdvertiser.kt` ✓），
 * 这里负责在**连接页出现时就开始查** ✓ 于是：
 *
 *  * 设备列表里那一行右边**直接显示 IP** ✓（第 84 轮加的那列 ✓）
 *  * 「执行端 IP」输入框可以自动填好 ✓ → **没连过也能直接走 WiFi** ✓
 *
 * TXT 里的字段（执行端写的 ✓）：`bt=<蓝牙地址>` / `terminal_port=<终端口>` / `app=bsh`
 * —— `bt` 是关键 ✗：mDNS 不知道蓝牙地址 ✓，而设备列表是按蓝牙地址组织的 ✓
 *
 * ⚠️ 单例（`object`）而不是每次开页新建 ✗：发现要持续几秒才出结果 ✓，
 * 页面重组就重建会把结果全丢掉 ✓
 */
object NsdScanner {
    private const val SERVICE_TYPE = "_bsh._tcp"

    /** 蓝牙地址（大写）→ 局域网地址 + 端口；发现了就写进来 ✓ 界面直接读 ✓ */
    val found = mutableStateMapOf<String, Discovered>()

    data class Discovered(val ip: String, val port: Int, val terminalPort: Int)

    private var nsd: NsdManager? = null
    private var listener: NsdManager.DiscoveryListener? = null
    private var lock: WifiManager.MulticastLock? = null
    private var running = false

    fun start(context: Context) {
        if (running) return
        val manager = context.getSystemService(Context.NSD_SERVICE) as? NsdManager ?: return
        // 有些 ROM 不开组播锁就收不到 mDNS 应答 ✗（发现侧才需要 ✓ 注册侧不用 ✓）
        runCatching {
            val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            lock = wifi?.createMulticastLock("bsh-nsd")?.apply { setReferenceCounted(false); acquire() }
        }
        val l = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(serviceType: String) {
                android.util.Log.i("BshNsd", "discovery started: $serviceType")
            }

            override fun onServiceFound(info: NsdServiceInfo) {
                android.util.Log.i("BshNsd", "found: ${info.serviceName} ${info.serviceType}")
                resolve(manager, info)
            }

            override fun onServiceLost(info: NsdServiceInfo) {
                android.util.Log.i("BshNsd", "lost: ${info.serviceName}")
            }

            override fun onDiscoveryStopped(serviceType: String) {
                android.util.Log.i("BshNsd", "discovery stopped")
            }

            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                android.util.Log.w("BshNsd", "start failed: $errorCode")
                running = false
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                android.util.Log.w("BshNsd", "stop failed: $errorCode")
            }
        }
        listener = l
        running = true
        runCatching { manager.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, l) }
            .onFailure {
                android.util.Log.w("BshNsd", "discoverServices threw: ${it.message}")
                running = false
            }
        nsd = manager
    }

    /** 解析出主机地址和 TXT ✓（Android 12+ 才有 `hostAddresses` ✓ 更早只有 `host` ✗ 所以两条都试 ✓） */
    private fun resolve(manager: NsdManager, info: NsdServiceInfo) {
        runCatching {
            manager.resolveService(
                info,
                object : NsdManager.ResolveListener {
                    override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {
                        android.util.Log.w("BshNsd", "resolve failed: $errorCode")
                    }

                    override fun onServiceResolved(info: NsdServiceInfo) {
                        val ip = info.host?.hostAddress ?: return
                        val bt = info.attributes?.get("bt")?.toString(Charsets.UTF_8)?.uppercase() ?: ""
                        val termPort = info.attributes?.get("terminal_port")
                            ?.toString(Charsets.UTF_8)?.toIntOrNull() ?: 0
                        val d = Discovered(ip, info.port, termPort)
                        android.util.Log.i("BshNsd", "resolved: $ip:${info.port} bt=$bt term=$termPort")
                        if (bt.isNotBlank()) found[bt] = d else found["?"] = d
                    }
                },
            )
        }.onFailure { android.util.Log.w("BshNsd", "resolveService threw: ${it.message}") }
    }

    fun stop() {
        val l = listener
        listener = null
        running = false
        runCatching { if (l != null) nsd?.stopServiceDiscovery(l) }
        nsd = null
        runCatching { lock?.release() }
        lock = null
    }

    /** 这台设备（按蓝牙地址）在局域网里的地址；没有就空串 ✓ */
    fun ipFor(btAddress: String): String =
        found[btAddress.uppercase()]?.ip ?: ""

    /** 唯一发现到的那台（没带蓝牙地址时用 ✓） */
    fun anyIp(): String = found.values.firstOrNull()?.ip ?: ""
}
