package com.bshell.server

import android.content.pm.PackageManager
import rikka.shizuku.Shizuku

/**
 * Shizuku 接入。
 *
 * Shizuku 让我们**不 root 也能以 `shell` 身份执行命令**：它靠 adb 或 root 起一个
 * 常驻进程，那个进程持有 shell 权限，App 通过 binder 请它代劳。
 *
 * ## 接入方式
 *
 * binder 是**送过来**的，不是我们去拿的：Shizuku 管理器会调用我们清单里声明的
 * `rikka.shizuku.ShizukuProvider`（authority `<包名>.shizuku`），把 binder 交进来。
 * 所以整个流程是「装上 Shizuku → 启动它 → 打开本 App → 它就认到 binder 了」。
 *
 * ## 这里只负责「能不能用」
 *
 * 真正的命令执行要走 UserService（跑在 shell 身份下的一个 Service），
 * 因为 Shizuku 没有「su -c」那样的一行式写法，只有 IPC。
 */
object ShizukuShell {

    /** 权限请求码，随便是多少，只要回调里对得上。 */
    const val REQUEST_CODE = 4001

    /** Shizuku 服务在不在。没装、或者装了但没启动，都是 false。 */
    fun isReady(): Boolean = try {
        Shizuku.pingBinder()
    } catch (_: Throwable) {
        // 没装 Shizuku 时类还在（我们依赖了它的库），但调用会抛。
        // 这里必须吞掉：界面上的「Shizuku 可用吗」不应该把 App 弄崩。
        false
    }

    /** 已经拿到权限了吗。 */
    fun hasPermission(): Boolean {
        if (!isReady()) return false
        return try {
            Shizuku.checkSelfPermission() == PackageManager.PERMISSION_GRANTED
        } catch (_: Throwable) {
            false
        }
    }

    /** Shizuku 服务版本；-1 = 没连上。 */
    fun serviceVersion(): Int = try {
        if (Shizuku.pingBinder()) Shizuku.getVersion() else -1
    } catch (_: Throwable) {
        -1
    }

    /** 是不是「已经能拿来执行命令」的状态。 */
    fun canElevate(): Boolean = hasPermission()

    /** 申请权限。结果通过 [Shizuku.addRequestPermissionResultListener] 异步回来。 */
    fun requestPermission(): Boolean {
        if (!isReady()) return false
        return try {
            Shizuku.requestPermission(REQUEST_CODE)
            true
        } catch (_: Throwable) {
            false
        }
    }

    /** 交给用户的 sysfs 上下文（诊断用）：`u:r:shell:s0` 就说明是 shell 身份。 */
    fun selinuxContext(): String = try {
        if (Shizuku.pingBinder()) Shizuku.getSELinuxContext() ?: "" else ""
    } catch (_: Throwable) {
        ""
    }

    /**
     * 一句话状态，给界面和 `bsh.shizuku` 广播用。
     *
     * 返回值刻意是**机器可读**的：`BSH_SHIZUKU ready=1 perm=1 ver=13 context=u:r:shell:s0`
     */
    fun describe(): String {
        val ready = isReady()
        val perm = hasPermission()
        return "BSH_SHIZUKU ready=${if (ready) 1 else 0}" +
            " perm=${if (perm) 1 else 0}" +
            " ver=${serviceVersion()}" +
            " context=${selinuxContext()}"
    }

    // -----------------------------------------------------------------------
    // rish：真正拿来执行命令的那个脚本
    // -----------------------------------------------------------------------

    /**
     * `rish` 脚本的绝对路径；拿不到就返回 null。
     *
     * **它在 native 库目录里，不在 assets 里。** 原因值得记一笔：
     *
     * 安卓的 SELinux **不允许 App 执行自己数据目录或 /data/local/tmp 里的文件**
     * （实测两者都是 `Permission denied`，Termux 也是靠 lib 目录绕过去的）。
     * APK 的 `lib/<abi>/` 是唯一「既能被 App 执行、又只读」的地方——所以
     * `rish` 和它的 dex 是当 native 库打进来的（`jniLibs/arm64-v8a/`）。
     *
     * 代价：那里的文件必须叫 `lib*.so`，所以 dex 改名为 `librishdex.so`，
     * 脚本里对应的那一行也跟着改了（见 `librish.so` 的注释）。
     *
     * 顺带解决了另一个麻烦：Android 14+ 要求 `app_process` 加载的 dex
     * **不可写**，而 lib 目录天生只读，不用再自己 `chmod`。
     */
    fun rishPath(context: android.content.Context): String? {
        val dir = context.applicationInfo.nativeLibraryDir ?: return null
        val script = java.io.File(dir, "librish.so")
        val dex = java.io.File(dir, "librishdex.so")
        if (!script.isFile || !dex.isFile) return null
        return script.absolutePath
    }

    /** 兼容旧调用点：路径拿不到时返回 null（调用方会退回普通身份）。 */
    fun ensureRish(context: android.content.Context): String? = rishPath(context)
}