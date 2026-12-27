package com.bshell.server

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo

/**
 * 把执行端**广播到局域网**（mDNS / NSD）—— 2026-10-04 用户要的"扫描时就能拿到 IP"。
 *
 * 为什么需要它 ✓：经典蓝牙**给不出 IP** ✗（那一条链路上没有这一层 ✓），
 * 所以客户端原来只能"连过一次之后，由执行端在握手里把 IP 报上来" ✓ —— 那就得先连过 ✗。
 * 现在执行端在局域网里注册一个 `_bsh._tcp` 服务 ✓，客户端**扫描时**顺手查一下局域网，
 * 没连过也能拿到 **IP + 端口** ✓。
 *
 * 注册侧不需要额外权限 ✓（发现侧在客户端，某些 ROM 还要一个 multicast lock ✓ 到时候再说 ✓）。
 *
 * 与 BLE 广播的分工（用户要求两条都做 ✓）：
 *  * mDNS：同一局域网内可用 ✓ 拿到的是**精确的 IP + 端口** ✓
 *  * BLE：不依赖局域网 ✓ 但广播包很小（塞不下太多字 ✓）—— 放一个短标识 ✓
 */
object NsdAdvertiser {
    private const val SERVICE_TYPE = "_bsh._tcp"

    private var listener: NsdManager.RegistrationListener? = null
    private var registered = false
    private var lastName = ""
    /**
     * **正在注册中**的标记（第 104 轮加）。
     *
     * 原来只判 `registered && name == lastName` ✗ —— 而 `registerService` 是**异步**的 ✓
     * `onServiceRegistered` 要过一会儿才回来 ✓。这中间 `publishNetInfo()` 被再调一次
     * （App 启动时 WiFi 通道 + 终端通道各起一次 ✓ 就会连着调两次 ✓）
     * 就会又走一遍 `stop()` + `registerService` ✓ —— 系统日志里于是出现**两条**
     * `[MdnsAdvertiser] Adding service` ✓（第 95 轮实测看到 ✓）无害但不干净 ✓
     */
    private var pendingName = ""

    /** 注册（或按新端口重注册）。`publishNetInfo` 每次上报网络信息时都会调它 ✓ 幂等 ✓ */
    fun publish(context: Context, port: Int, terminalPort: Int, btAddress: String = "") {
        if (port <= 0) return
        val name = "bsh-$port-$terminalPort"
        // 端口没变就不重复注册 ✗（含**注册中**的情况 ✓ 见 pendingName 的注释 ✓）
        if (registered && name == lastName) return
        if (pendingName == name) return
        stop(context)
        pendingName = name

        val info = NsdServiceInfo().apply {
            serviceName = name
            serviceType = SERVICE_TYPE
            setPort(port)
            // TXT 里带上终端端口 ✓ 客户端解析它就能把两条通道都填好 ✓
            setAttribute("terminal_port", terminalPort.toString())
            setAttribute("app", "bsh")
            // ★ **蓝牙地址**：mDNS 本身不知道蓝牙的事 ✗，而客户端要靠它把
            //   "在局域网里发现的这台机器" 对上"设备列表里的那一行" ✓
            //   （列表是按蓝牙地址组织的 ✓）没有它，客户端只能拿到一个孤零零的 IP ✗
            if (btAddress.isNotBlank()) setAttribute("bt", btAddress)
        }
        val nsd = context.getSystemService(Context.NSD_SERVICE) as? NsdManager ?: return
        val l = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(info: NsdServiceInfo) {
                registered = true
                lastName = name
                pendingName = ""
                ServerService.appendLog(
                    "局域网广播已注册：${info.serviceName}（${info.serviceType}）" +
                        " 文件 $port / 终端 $terminalPort"
                )
            }

            override fun onRegistrationFailed(info: NsdServiceInfo, errorCode: Int) {
                registered = false
                pendingName = ""
                ServerService.appendLog("局域网广播注册失败：错误码 $errorCode")
            }

            override fun onServiceUnregistered(info: NsdServiceInfo) {
                registered = false
            }

            override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) {
                registered = false
            }
        }
        listener = l
        runCatching { nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, l) }
            .onFailure { ServerService.appendLog("局域网广播注册异常：${it.message}") }
    }

    fun stop(context: Context) {
        val l = listener ?: return
        listener = null
        registered = false
        val nsd = context.getSystemService(Context.NSD_SERVICE) as? NsdManager
        runCatching { nsd?.unregisterService(l) }
    }
}
