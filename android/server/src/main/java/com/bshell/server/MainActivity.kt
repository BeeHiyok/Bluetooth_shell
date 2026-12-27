package com.bshell.server

import android.Manifest
import android.annotation.SuppressLint
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.View
import rikka.shizuku.Shizuku
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Toast
import android.app.Activity
import android.bluetooth.BluetoothAdapter
import com.bshell.server.databinding.ActivityMainBinding
import kotlin.concurrent.thread

/**
 * 执行端的设置界面。
 *
 * 界面本身不跑会话，只负责写配置、启停 [ServerService]，以及显示日志。
 * 配置存在 SharedPreferences 里，服务被系统重启后照样能读到。
 */
class MainActivity : Activity() {

    private lateinit var binding: ActivityMainBinding
    private val ui = Handler(Looper.getMainLooper())
    private var suPath = ""

    /** 模式下拉框的取值，和 Rust 侧的 0/1/2 对应。 */
    private val modes = listOf(
        ModeSetting(0, R.string.mode_auto),
        ModeSetting(1, R.string.mode_exec),
        ModeSetting(2, R.string.mode_shell),
    )

    private data class ModeSetting(val value: Int, val labelRes: Int)

    private val logPoller = object : Runnable {
        override fun run() {
            renderLog()
            // 顺便刷 WiFi 地址和连接数：通道是服务在后台开的，
            // 什么时候真的起来、接了几条，只有轮询才看得到。
            if (binding.wifiCheck.isChecked) updateWifiAddress()
            // ★ 状态标签也跟着轮询 ✓（用户 2026-10-05 报：服务其实在监听，
            //   主页却写着"服务未启动" ✗）——原来只在 onResume / 手动启停后刷一次 ✗
            //   服务被开机自启或 adb 广播拉起时，页面开着就永远不更新 ✓
            updateServiceState()
            ui.postDelayed(this, 700)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        // 标题带上软件版本，后面再跟上执行核（Rust 那部分）的版本：
        // 报问题的时候一眼就能看出装的是哪一版。
        binding.versionText.text =
            getString(R.string.app_name) + "  v" + appVersion() + "\n" +
                getString(R.string.version_line, BshNative.nativeServerVersion())

        setupModeSpinner()
        loadSettings()
        requestNotificationPermissionIfNeeded()
        requestBluetoothPermissionsIfNeeded()

        binding.probeRootButton.setOnClickListener { probeRoot() }
        binding.toggleButton.setOnClickListener { toggleService() }
        binding.batteryButton.setOnClickListener { requestIgnoreBatteryOptimizations() }
        binding.discoverableButton.setOnClickListener { requestDiscoverable() }
        binding.clearLogButton.setOnClickListener {
            ServerService.clearLog()
            renderLog()
        }
        // root 那一行没有开关了：**身份由客户端点名**，服务端只负责「有没有」。
        // 按钮是「申请 root 权限」——跑一次 su 本身就会让 Magisk / KernelSU
        // 弹出授权框，这个动作就是在申请。
        //
        // **打开 App 就自动查一次**，和 Shizuku 那一行一样：用户不用先点按钮
        // 才知道自己有没有 root。第一次会弹授权框，那也是「申请」的一部分。
        probeRoot(auto = true)

        // ------------------------------------------------------------------
        // Shizuku：不 root 也能以 shell 身份执行命令。
        //
        // 注意它和 root 是**两种独立**的提权方式，不要互相覆盖设置。
        // ------------------------------------------------------------------
        setupShizuku()        // 允许未配对接入：无头设备（电视盒子 / 车机 / 开发板）上没人能点
        // 系统配对框，关了它那种机器就连不上了。开着走的是不安全通道，
        // 蓝牙层不加密，认证靠协议里的 token。
        binding.allowUnpairedCheck.setOnCheckedChangeListener { _, _ ->
            persistSettings()
        }

        // WiFi 通道 + 存储权限
        binding.wifiStorageButton.setOnClickListener { requestStoragePermission() }
        binding.wifiPortInput.setOnFocusChangeListener { _, hasFocus ->
            if (!hasFocus) persistSettings()
        }
    }

    /** 往界面上那条日志里补一行（存储权限的结果提示用）。 */
    private fun appLog(line: String) {
        Toast.makeText(this, line, Toast.LENGTH_LONG).show()
        ServerService.appendLog(line)
    }

    override fun onResume() {
        super.onResume()
        ui.post(logPoller)
        updateServiceState()
    }

    override fun onPause() {
        super.onPause()
        ui.removeCallbacks(logPoller)
        persistSettings()
    }

    // -----------------------------------------------------------------------
    // 配置
    // -----------------------------------------------------------------------

    /**
     * 应用版本名。
     *
     * 从 PackageManager 读，而不是 BuildConfig：版本号的唯一来源是 cargo 的
     * Cargo.toml，构建时注入 versionName，这里读的就是它，不会有两份。
     */
    private fun appVersion(): String = try {
        packageManager.getPackageInfo(packageName, 0).versionName ?: ""
    } catch (e: Exception) {
        ""
    }

    private fun setupModeSpinner() {
        val labels = modes.map { getString(it.labelRes) }
        binding.modeSpinner.adapter = ArrayAdapter(
            this,
            android.R.layout.simple_spinner_dropdown_item,
            labels,
        )
        binding.modeSpinner.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(p: AdapterView<*>?, v: View?, pos: Int, id: Long) {
                persistSettings()
            }

            override fun onNothingSelected(p: AdapterView<*>?) = Unit
        }
    }

    private fun loadSettings() {
        val p = getSharedPreferences(ServerService.PREFS, MODE_PRIVATE)
        binding.tokenInput.setText(p.getString(ServerService.KEY_TOKEN, "").orEmpty())
        binding.cwdInput.setText(
            p.getString(ServerService.KEY_CWD, DEFAULT_CWD).orEmpty()
        )
        // 上次探测到的 su 先显示出来，随后那次自动探测会刷新它。
        // 没有开关可恢复了——root 不是「模式」，是服务端的一种能力。
        suPath = p.getString(ServerService.KEY_SU_PATH, "").orEmpty()
        val mode = p.getInt(ServerService.KEY_MODE, 0)
        binding.modeSpinner.setSelection(modes.indexOfFirst { it.value == mode }.coerceAtLeast(0))
        // 默认开：无头设备上没人能点系统配对框，要求先配对等于永远连不上。
        binding.allowUnpairedCheck.isChecked =
            p.getBoolean(ServerService.KEY_ALLOW_UNPAIRED, true)

        // ---- WiFi 通道 ----
        binding.wifiPortInput.setText(
            p.getInt(ServerService.KEY_WIFI_PORT, ServerService.DEFAULT_WIFI_PORT).toString()
        )
        // 先设监听再设值，避免加载时就把通道开起来（那是用户点开关才做的事）。
        binding.wifiCheck.setOnCheckedChangeListener { _, checked ->
            persistSettings()
            if (checked) startWifi() else stopWifi()
        }
        binding.wifiCheck.isChecked = p.getBoolean(ServerService.KEY_WIFI_ENABLED, false)
        // 上次是开着的，界面上勾回来了但服务可能还没起（进程重启过），补一次。
        if (binding.wifiCheck.isChecked) startWifi()
        updateWifiAddress()
    }

    private fun persistSettings() {
        // 下拉框的 adapter 还没装好时 selectedItemPosition 会是 -1，夹一下更稳。
        val modeIndex = binding.modeSpinner.selectedItemPosition
            .coerceIn(0, modes.size - 1)
        getSharedPreferences(ServerService.PREFS, MODE_PRIVATE).edit()
            .putString(ServerService.KEY_TOKEN, binding.tokenInput.text.toString())
            .putString(ServerService.KEY_CWD, binding.cwdInput.text.toString())
            // 不再存 as_root：那个开关删了。su 路径要存——它是服务端
            // 「有没有 root 能力」的依据。
            .putString(ServerService.KEY_SU_PATH, suPath)
            .putInt(ServerService.KEY_MODE, modes[modeIndex].value)
            .putBoolean(
                ServerService.KEY_ALLOW_UNPAIRED,
                binding.allowUnpairedCheck.isChecked,
            )
            .putBoolean(
                ServerService.KEY_WIFI_ENABLED,
                binding.wifiCheck.isChecked,
            )
            .putInt(
                ServerService.KEY_WIFI_PORT,
                binding.wifiPortInput.text.toString().toIntOrNull()
                    ?: ServerService.DEFAULT_WIFI_PORT,
            )
            .apply()
    }

    // -----------------------------------------------------------------------
    // WiFi 通道
    // -----------------------------------------------------------------------

    private fun startWifi() {
        val port = binding.wifiPortInput.text.toString().toIntOrNull()
            ?.coerceIn(1024, 65535) ?: ServerService.DEFAULT_WIFI_PORT
        val intent = Intent(this, ServerService::class.java)
            .setAction(ServerService.ACTION_WIFI_START)
            .putExtra(ServerService.EXTRA_WIFI_PORT, port)
        // 从 Activity 发给自己的前台服务，Android 8+ 必须走 startForegroundService。
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            startForegroundService(intent)
        } else {
            startService(intent)
        }
        binding.wifiAddressText.text = getString(R.string.wifi_starting)
    }

    private fun stopWifi() {
        startService(
            Intent(this, ServerService::class.java)
                .setAction(ServerService.ACTION_WIFI_STOP)
        )
        binding.wifiAddressText.text = getString(R.string.wifi_off)
    }

    /** 把「本机地址:端口」显示出来，客户端照着填就能连。 */
    private fun updateWifiAddress() {
        if (!binding.wifiCheck.isChecked) {
            binding.wifiAddressText.text = getString(R.string.wifi_off)
            return
        }
        val port = ServerService.wifiPort()
        if (port == 0) {
            binding.wifiAddressText.text = getString(R.string.wifi_starting)
            return
        }
        val addr = localIpv4()?.let { "$it:$port" } ?: ":$port"
        binding.wifiAddressText.text = getString(
            R.string.wifi_clients,
            getString(R.string.wifi_addr, addr),
            ServerService.wifiConnections(),
        )
    }

    /** 本机在局域网 / 热点里的 IPv4 地址。 */
    private fun localIpv4(): String? = try {
        java.net.NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { it.inetAddresses.toList() }
            .filterIsInstance<java.net.Inet4Address>()
            .firstOrNull { !it.isLoopbackAddress }
            ?.hostAddress
    } catch (_: Exception) {
        null
    }

    /**
     * 申请存储权限。
     *
     * 分三代处理，因为系统给的入口完全不同：
     * - Android 11+：得跳系统设置页开「所有文件访问」
     * - Android 6~10：普通运行时弹窗
     * - 更早：安装时就给了
     */
    private fun requestStoragePermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            if (android.os.Environment.isExternalStorageManager()) {
                appLog(getString(R.string.storage_ok))
                return
            }
            appLog(getString(R.string.storage_settings))
            runCatching {
                startActivity(
                    Intent(android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
                        .setData(android.net.Uri.parse("package:$packageName"))
                )
            }.onFailure {
                startActivity(Intent(android.provider.Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))
            }
        } else {
            requestPermissions(
                arrayOf(
                    android.Manifest.permission.READ_EXTERNAL_STORAGE,
                    android.Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ),
                REQ_STORAGE,
            )
            appLog(getString(R.string.storage_request))
        }
    }

    /**
     * 探测 root。
     *
     * 必须放后台线程：Magisk 第一次会弹授权框，等用户点确认可能要好几秒。
     */
    private fun probeRoot(auto: Boolean = false) {
        binding.probeRootButton.isEnabled = false
        binding.suPathText.visibility = View.VISIBLE
        // 自动探测时不要用「正在检测」去盖掉用户刚看到的东西——它马上就出结果。
        if (!auto) binding.suPathText.text = getString(R.string.probing_root)
        thread(name = "bsh-probe") {
            val probe = BshNative.parseRootProbe(BshNative.nativeProbeRoot())
            ui.post {
                binding.probeRootButton.isEnabled = true
                suPath = if (probe.available) probe.suPath else ""
                binding.suPathText.text = when {
                    !probe.available -> getString(R.string.root_none)
                    // 认出管理器就报名字和版本码：Magisk 27001、KernelSU 32602。
                    // 版本码比 "27.0" 更能对上号——用户装的是哪个版本一看就知道。
                    probe.manager.isNotEmpty() && probe.version.isNotEmpty() ->
                        getString(R.string.root_ok_manager, probe.manager, probe.version, probe.suPath)
                    else -> getString(R.string.root_ok_plain, probe.suPath)
                }
                if (probe.available) {
                    val who = if (probe.manager.isNotEmpty()) {
                        "${probe.manager} ${probe.version}"
                    } else {
                        "未知管理器"
                    }
                    ServerService.appendLog("root 可用：$who（${probe.suPath}）")
                } else {
                    ServerService.appendLog("root 不可用：${probe.detail}")
                }
                persistSettings()
            }
        }
    }

    // -----------------------------------------------------------------------
    // 启停
    // -----------------------------------------------------------------------

    private fun toggleService() {
        val intent = Intent(this, ServerService::class.java)
        if (serviceRunning()) {
            intent.action = ServerService.ACTION_STOP
            startService(intent)
            ServerService.appendLog("已请求停止服务")
        } else {
            persistSettings()
            intent.action = ServerService.ACTION_START
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent)
            } else {
                startService(intent)
            }
        }
        ui.postDelayed({ updateServiceState() }, 300)
    }

    /**
     * 服务**此刻**在不在跑。
     *
     * ★ 不再读 SharedPreferences 里那个 `enabled` 位 ✗（用户 2026-10-05 报
     * "服务好像默认就开始监听了，主页却写着服务未启动" ✓）：
     * 那个位是**写入那一刻的快照** ✓；执行端会被开机自启 / adb 广播 /
     * 系统重建前台服务拉起 ✓ —— 界面在它写入之前读过一次 ✗ 就会一直停在旧状态上 ✗
     * （`logPoller` 每 700ms 刷一次日志 ✓ 但状态来源本身错了 ✗ 刷也刷不出来 ✓）。
     *
     * 现在问 Service 自己的生命周期标记 ✓：服务和 Activity 同进程 ✓ 这是权威的 ✓
     */
    private fun serviceRunning(): Boolean = ServerService.isRunning

    private fun updateServiceState() {
        val running = serviceRunning()
        binding.toggleButton.text =
            getString(if (running) R.string.stop_service else R.string.start_service)
        binding.statusText.text =
            getString(if (running) R.string.status_running else R.string.status_stopped)
    }

    /**
     * 让本机在一段时间内可被发现。
     *
     * 和手机连手环是一回事：**手环得先进入配对模式**，手机才搜得到。
     * 执行端这里就是那个「配对模式」——打开之后对方的「扫描设备」才能看到本机，
     * 然后在对方那边点一下就能配对并连上，不用先去系统设置里手动配对。
     */
    private fun requestDiscoverable() {
        val intent = Intent(BluetoothAdapter.ACTION_REQUEST_DISCOVERABLE).putExtra(
            BluetoothAdapter.EXTRA_DISCOVERABLE_DURATION,
            DISCOVERABLE_SECONDS,
        )
        try {
            startActivityForResult(intent, DISCOVERABLE_REQUEST)
        } catch (e: Exception) {
            toast(getString(R.string.discoverable_failed))
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != DISCOVERABLE_REQUEST) return
        // 系统返回的是「可被发现的秒数」，用户拒绝时是 RESULT_CANCELED。
        if (resultCode > 0) {
            ServerService.appendLog("已设为可被发现 ${resultCode}s")
            toast(getString(R.string.discoverable_ok))
        } else {
            toast(getString(R.string.discoverable_denied))
        }
    }

    /**
     * 申请忽略电池优化。
     *
     * 不申请的话，息屏一段时间后 Doze 会把网络和 CPU 掐掉，蓝牙连接就断了。
     */
    @SuppressLint("BatteryLife")
    private fun requestIgnoreBatteryOptimizations() {
        val pm = getSystemService(PowerManager::class.java)
        if (pm.isIgnoringBatteryOptimizations(packageName)) {
            toast(getString(R.string.battery_already_ok))
            return
        }
        try {
            startActivity(
                Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS)
                    .setData(Uri.parse("package:$packageName"))
            )
        } catch (e: Exception) {
            // 有些 ROM 没有这个页面，退回到电池优化列表让用户自己找。
            runCatching {
                startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
            }.onFailure { toast(getString(R.string.battery_manual)) }
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
    }

    /**
     * Android 12 起 `listenUsingRfcommWithServiceRecord` 需要运行时权限。
     *
     * 不申请的话服务会直接抛 SecurityException，界面上只看到「服务已启动」但
     * 日志里一条监听记录都没有。
     */
    private fun requestBluetoothPermissionsIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        val needed = listOf(
            Manifest.permission.BLUETOOTH_CONNECT,
            Manifest.permission.BLUETOOTH_SCAN,
        ).filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (needed.isNotEmpty()) {
            requestPermissions(needed.toTypedArray(), 101)
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != 101) return
        val denied = permissions.filterIndexed { i, _ ->
            grantResults.getOrNull(i) != PackageManager.PERMISSION_GRANTED
        }
        if (denied.isNotEmpty()) {
            toast(getString(R.string.need_bluetooth_permission))
        } else {
            ServerService.appendLog("蓝牙权限已授予")
        }
    }

    // -----------------------------------------------------------------------
    // 日志
    // -----------------------------------------------------------------------

    private fun renderLog() {
        val lines = ServerService.logSnapshot()
        binding.logText.text =
            if (lines.isEmpty()) getString(R.string.no_log) else lines.joinToString("\n")
        // 跟着滚到底
        binding.logScroll.post { binding.logScroll.fullScroll(View.FOCUS_DOWN) }
    }

    private fun toast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    private companion object {
        /**
         * 默认工作目录。
         *
         * 用应用自己的下载目录：收到的文件就落这儿，一进去就能看到刚传过来的
         * 东西，能直接 ls / cp / 解压。
         * 用 /data/local/tmp 的话，文件管理器里根本找不到那个目录。
         */
        const val DEFAULT_CWD = "/sdcard/Download/BluetoothShell"

        /** 「可被发现」的有效时长。系统上限是 3600 秒。 */
        const val DISCOVERABLE_SECONDS = 300

        const val DISCOVERABLE_REQUEST = 200

        /** 存储权限的请求码（Android 10 及以前的普通弹窗用）。 */
        const val REQ_STORAGE = 1001
    }

    // -----------------------------------------------------------------------
    // Shizuku
    // -----------------------------------------------------------------------

    private val shizukuPermissionListener = Shizuku.OnRequestPermissionResultListener { _, grantResult ->
        // 回调在 binder 线程上，刷界面要回主线程。
        ui.post {
            binding.shizukuText.text = if (grantResult == android.content.pm.PackageManager.PERMISSION_GRANTED) {
                getString(R.string.shizuku_ready, ShizukuShell.selinuxContext(), ShizukuShell.serviceVersion())
            } else {
                getString(R.string.shizuku_need_perm)
            }
            ServerService.appendLog(ShizukuShell.describe())
        }
    }

    private fun setupShizuku() {
        // **打开 App 就显示状态**，和 root 那一行一样：用户不用先点按钮才知道
        // Shizuku 通没通。
        updateShizukuStatus()
        // 权限申请按钮保留——那是「申请到权限」，不是「用不用它」。
        // 用不用由客户端在 HELLO 里点名。
        binding.shizukuButton.setOnClickListener {
            if (!ShizukuShell.isReady()) {
                // 没在跑就没必要申请——先把 Shizuku 打开。
                toast(getString(R.string.shizuku_reinstall))
                return@setOnClickListener
            }
            if (ShizukuShell.hasPermission()) {
                updateShizukuStatus()
                return@setOnClickListener
            }
            if (ShizukuShell.requestPermission()) {
                toast(getString(R.string.shizuku_requested))
            }
        }
        // 只在界面活着的时候注册，避免泄漏。
        runCatching { Shizuku.addRequestPermissionResultListener(shizukuPermissionListener) }
    }

    private fun updateShizukuStatus() {
        binding.shizukuText.text = when {
            !ShizukuShell.isReady() -> getString(R.string.shizuku_missing)
            !ShizukuShell.hasPermission() -> getString(R.string.shizuku_need_perm)
            else -> getString(
                R.string.shizuku_ready,
                ShizukuShell.selinuxContext(),
                ShizukuShell.serviceVersion(),
            )
        }
    }}
