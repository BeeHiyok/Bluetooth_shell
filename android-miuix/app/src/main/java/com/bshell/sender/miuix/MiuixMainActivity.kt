package com.bshell.sender.miuix

import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import com.bshell.sender.miuix.session.PendingTransfer
import com.bshell.sender.miuix.ui.MainShell
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.darkColorScheme
import top.yukonga.miuix.kmp.theme.lightColorScheme

/**
 * -m 分叉版的入口。
 *
 * 阶段 0 时这里是个空壳（一页 `TopAppBar` + 一个黑框），只用来证明三件事：
 * 新工具链能编出 APK、MIUIX 组件能调、原版那 2017 行的 `TerminalView` 能用
 * `AndroidView` 原样嵌进来。
 *
 * 现在它只做两件事：**边到边**和**主题**，界面交给 [MainShell] 的四栏外壳。
 *
 * **边到边**照 KernelSU 那套：状态栏/导航栏透明，内容画到下面去，
 * 这样终端和底栏能真正占满屏幕。只照做法，不抄代码（KernelSU 是 GPL-3.0，本分叉闭源）。
 *
 * 输入法由 Compose 处理：终端区域挂 `imePadding()`。原版那套「输入法弹出就按
 * 字段名单收起内容区」的逻辑在这里不存在——那正是「大片空白 / 输入框被藏」的来源。
 */
class MiuixMainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.auto(TRANSPARENT, TRANSPARENT),
            navigationBarStyle = SystemBarStyle.auto(TRANSPARENT, TRANSPARENT),
        )
        // 有些 ROM 会忽略清单里的 adjustResize，改成整体上推 pan，
        // 结果正在编辑的输入框被推出屏幕。代码里再声明一次，能救回一部分机型（原版经验）。
        window.setSoftInputMode(android.view.WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)

        setContent {
            // 跟随系统深浅色。要接「莫奈取色」时换成 ThemeController 版本即可（API 已确认存在）。
            MiuixTheme(
                colors = if (isSystemInDarkTheme()) darkColorScheme() else lightColorScheme(),
            ) {
                MainShell()
            }
        }
    }

    /**
     * 解析 adb 传来的参数。
     *
     * **放在 `onResume` 而不是 `onNewIntent`**：后者用可空签名在 Android 12 上
     * **根本覆盖不到平台方法** ✗（静默失效、一点报错都没有 —— 原版踩过并记了注释）。
     * Activity 已在前台时 `am start` 的意图会走这条路，脚本测试全靠它。
     */
    private fun consumeIntent() {
        val local = intent?.getStringExtra("bsh_local")
        val remote = intent?.getStringExtra("bsh_remote")
        val threads = intent?.getIntExtra("bsh_threads", 4) ?: 4
        val action = intent?.getStringExtra("bsh_action")
        android.util.Log.i("BshClient", "BSH_INTENT action=" + action + " local=" + local + " remote=" + remote)
        if (!action.isNullOrBlank()) {
            when (action) {
                "report", "status" -> PendingTransfer.reportRequested = true
                "upload" -> if (!local.isNullOrBlank()) {
                    PendingTransfer.upload = Triple(local, remote ?: "", threads)
                }
                "download" -> if (!remote.isNullOrBlank()) {
                    PendingTransfer.download = remote to threads
                }
            }
        }
    }

    /**
     * **应用已经在前台时，`am start` 只走这里，不走 `onResume`** ✗
     *
     * 这是我这个分叉上第 4 次踩「看似连上了、其实没人消费」的坑：
     * 上一版我把解析逻辑全放在 `onResume`，冷启动能触发，但脚本对一个
     * **已经在前台**的 App 发 `am start` 时，系统只投递 `onNewIntent` ✗
     * → 表现为「Warning: Activity not started, intent has been delivered…」
     *   然后**什么都没发生** ✗ 而且看不出哪里错。
     *
     * ⚠️ 签名**必须非空**：原版注释说得很清楚 —— 写成可空参数
     * （`intent: Intent?`）在 Android 12 上**根本覆盖不到平台方法** ✗
     * 静默失效、一点报错都没有。我上次为了绕这个坑干脆不用它，那是理解偏了 ✗
     * 原版的意思是「别用可空签名」，不是「别用它」✓
     *
     * `setIntent` 也不能漏 ✗：不调的话 `intent` 一直是最初那次启动的，
     * `consumeIntent()` 读到的永远是旧参数。
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        consumeIntent()
    }

    override fun onResume() {
        super.onResume()
        consumeIntent()
    }

    private companion object {
        const val TRANSPARENT = android.graphics.Color.TRANSPARENT
    }
}
