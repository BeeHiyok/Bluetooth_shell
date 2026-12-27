package com.bshell.server

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Build

/**
 * 开机自启——保活的第四道防线。
 *
 * 只有在用户上次是「已启动」状态时才拉起，避免用户明明关掉了、重启后又自己跑起来。
 */
class BootReceiver : BroadcastReceiver() {

    override fun onReceive(context: Context, intent: Intent) {
        val action = intent.action ?: return
        if (action != Intent.ACTION_BOOT_COMPLETED &&
            action != Intent.ACTION_LOCKED_BOOT_COMPLETED
        ) {
            return
        }

        val prefs = context.getSharedPreferences(ServerService.PREFS, Context.MODE_PRIVATE)
        if (!prefs.getBoolean(ServerService.KEY_ENABLED, false)) {
            ServerService.appendLog("开机：上次是停止状态，不自动启动")
            return
        }

        ServerService.appendLog("开机：自动拉起执行端服务")
        val start = Intent(context, ServerService::class.java)
            .setAction(ServerService.ACTION_START)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            context.startForegroundService(start)
        } else {
            context.startService(start)
        }
    }
}
