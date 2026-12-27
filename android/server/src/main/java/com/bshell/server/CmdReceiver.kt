package com.bshell.server

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * 用 adb 广播控制执行端，**命令短到能背下来**。
 *
 * 原来每条命令都得写全：
 * ```
 * adb shell am start-foreground-service \
 *   -a com.bshell.server.STATUS -n com.bshell.server/.ServerService
 * ```
 * 现在：
 * ```
 * adb shell am broadcast -a bsh.status
 * adb shell am broadcast -a bsh.config --es token abc12345
 * adb shell am broadcast -a bsh.wifi --ei port 8899
 * ```
 *
 * 无头设备（电视盒子、车机、开发板）重启之后没人能点界面，全靠这几条。
 *
 * 实现上只是**把广播翻译成原来那条 Service 意图**，真正的逻辑一行都没动
 * —— 两套入口共用同一份代码，不会出现「广播改了、界面没改」这种分叉。
 */
class CmdReceiver : BroadcastReceiver() {

    companion object {
        /** 广播动作前缀。短，是因为要手打。 */
        const val PREFIX = "bsh."

        const val ACTION_STATUS = "bsh.status"
        const val ACTION_CONFIG = "bsh.config"
        const val ACTION_WIFI = "bsh.wifi"
        const val ACTION_WIFI_STOP = "bsh.wifistop"
        /**
         * 查 Shizuku 状态。**不启服务**，直接把结果打日志——
         * 查状态不该有副作用。
         */
        const val ACTION_SHIZUKU = "bsh.shizuku"
        const val ACTION_START = "bsh.start"
        const val ACTION_STOP = "bsh.stop"
        /**
         * 一键清理全部保活会话。
         *
         * 「会话数量不上限」配的就是这条：执行端**不自动淘汰**任何会话
         * （没有数量上限、没有 TTL），想清只能人来点；无头设备上点不到界面，
         * 所以必须能用广播触发。
         */
        const val ACTION_SESSIONS_KILL = "bsh.sessions.kill"
        /** 列出存活会话和各自占用（走 STATUS 那套上报）。 */
        const val ACTION_SESSIONS = "bsh.sessions"
        /** 兼容：长名字也认，脚本里写惯了不容易改。 */
        const val ACTION_CONFIG_LONG = "com.bshell.server.CONFIG"
        const val ACTION_STATUS_LONG = "com.bshell.server.STATUS"
    }

    override fun onReceive(context: Context, intent: Intent) {
        // Shizuku 状态是个「查询」，不该顺手把服务拉起来。
        if (intent.action == ACTION_SHIZUKU) {
            ServerService.appendLog(ShizukuShell.describe())
            return
        }
        // 广播里的附加参数原样搬到 Service 意图上：`--es token x` 这类
        // 用法保持不变，用户不用记两套。
        val toService = Intent(context, ServerService::class.java)
        intent.extras?.let { toService.putExtras(it) }

        when (intent.action) {
            ACTION_STATUS, ACTION_STATUS_LONG -> toService.action = ServerService.ACTION_STATUS
            ACTION_CONFIG, ACTION_CONFIG_LONG -> toService.action = ServerService.ACTION_CONFIG
            ACTION_WIFI -> {
                toService.action = ServerService.ACTION_WIFI_START
                // `--ei port` 和 `--ei wifi_port` 都认，手滑写哪个都行。
                if (intent.hasExtra("port") && !intent.hasExtra(ServerService.EXTRA_WIFI_PORT)) {
                    toService.putExtra(ServerService.EXTRA_WIFI_PORT, intent.getIntExtra("port", 0))
                }
            }
            ACTION_WIFI_STOP -> toService.action = ServerService.ACTION_WIFI_STOP
            ACTION_STOP -> toService.action = ServerService.ACTION_STOP
            ACTION_START -> toService.action = ServerService.ACTION_START
            // 保活会话：清理 / 列出。两条都只是把动作翻译过去，
            // 真正干活的是 ServerService。
            ACTION_SESSIONS_KILL -> toService.action = ServerService.ACTION_SESSIONS_KILL
            ACTION_SESSIONS -> toService.action = ServerService.ACTION_STATUS
            // 前缀对但动作不认识：说一声，别静默吞掉。
            else -> {
                ServerService.appendLog("adb 广播：不认识的动作 ${intent.action}")
                return
            }
        }

        // 前台服务只能用 startForegroundService 拉起。
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) {
            context.startForegroundService(toService)
        } else {
            context.startService(toService)
        }
    }
}
