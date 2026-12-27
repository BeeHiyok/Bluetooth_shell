package com.bshell.sender

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.text.method.ScrollingMovementMethod
import android.view.View
import android.widget.ArrayAdapter
import android.widget.Toast
import com.bshell.sender.databinding.ActivityMainBinding

/** 配对超时：超过这么久还没配对成功就放弃，免得一直卡在「正在配对…」。 */
private const val BOND_TIMEOUT_MS = 30_000L

/**
 * 全部界面：选一台已配对的电脑、填入服务端打印的 token、连接，
 * 然后输入命令并实时看回传的输出。
 *
 * 界面上的每一段文字都来自 `strings.xml`，没有硬编码文案；
 * 默认资源是简体中文，英文放在 `values-en/`。
 */
class MainActivity : Activity(), ShellLink.Listener {

    private lateinit var binding: ActivityMainBinding
    private val ui = Handler(Looper.getMainLooper())

    private var adapter: BluetoothAdapter? = null
    private var devices: List<BluetoothDevice> = emptyList()
    private var link: ShellLink? = null

    /**
     * 扫描到的设备，按地址去重。**包含还没配对的**——这就是「像连手环那样」
     * 能连新设备的关键：原来只列 `bondedDevices`，用户得先去系统设置里配对。
     */
    private val discovered = linkedMapOf<String, BluetoothDevice>()

    /** 是否正在扫描附近设备。 */
    private var scanning = false

    /**
     * 等待配对完成后自动连接的设备。
     *
     * 连未配对的设备要先走配对：`createBond()` 之后系统弹确认框，
     * 配对成功会广播出来，那时才轮到我们连。
     */
    private var pendingDevice: BluetoothDevice? = null

    /** 配对超时，免得一直卡在「正在配对…」。 */
    private val bondTimeout = Runnable {
        if (pendingDevice != null) {
            pendingDevice = null
            setStatus(getString(R.string.bond_timeout))
        }
    }

    /** 扫描、配对、断开这些系统广播都在这里收。 */
    private val receiver = object : BroadcastReceiver() {
        @SuppressLint("MissingPermission")
        override fun onReceive(context: Context, intent: Intent) {
            when (intent.action) {
                BluetoothDevice.ACTION_FOUND -> {
                    val device = intent.bluetoothDevice() ?: return
                    // 已经配对的不用重复列。
                    if (device.bondState == BluetoothDevice.BOND_BONDED) return
                    if (discovered.containsKey(device.address)) return
                    discovered[device.address] = device
                    showDevices()
                }
                BluetoothAdapter.ACTION_DISCOVERY_STARTED -> {
                    scanning = true
                    updateScanButton()
                    setStatus(getString(R.string.scanning))
                }
                BluetoothAdapter.ACTION_DISCOVERY_FINISHED -> {
                    scanning = false
                    updateScanButton()
                    setStatus(
                        if (devices.isEmpty() && discovered.isEmpty()) {
                            getString(R.string.scan_found_nothing)
                        } else {
                            getString(R.string.scan_done, devices.size, discovered.size)
                        }
                    )
                }
                BluetoothDevice.ACTION_BOND_STATE_CHANGED -> {
                    val device = intent.bluetoothDevice() ?: return
                    val state = intent.getIntExtra(
                        BluetoothDevice.EXTRA_BOND_STATE,
                        BluetoothDevice.ERROR,
                    )
                    if (device.address != pendingDevice?.address) return
                    when (state) {
                        BluetoothDevice.BOND_BONDED -> {
                            ui.removeCallbacks(bondTimeout)
                            pendingDevice = null
                            // 配对好了，接着连——用户只点了一次「连接」。
                            connectTo(device)
                        }
                        BluetoothDevice.BOND_NONE -> {
                            ui.removeCallbacks(bondTimeout)
                            pendingDevice = null
                            setStatus(getString(R.string.bond_failed))
                        }
                    }
                }
            }
        }
    }

    /** 最近一条命令的 id，用于「取消」。 */
    private var lastCommandId: Int = -1

    /** 本次连接请求的会话模式，用来和服务端实际授予的做对比。 */
    private var requestedMode: Int = MODE_EXEC

    /** 服务端**实际授予**的模式（可能和请求的不同）。决定要不要上报窗口尺寸。 */
    private var grantedMode: Int = MODE_EXEC

    /**
     * 当前显示的是不是**终端页**。
     *
     * 键盘区（ESC/CTRL/…）的显隐要按它判断，见 [syncTerminalExtrasVisibility]。
     * 默认 true：启动时就是终端页。
     */
    private var showingTerminal = true

    /**
     * 当前这条连接是不是走「手动输入 IP」。
     *
     * 自动重连必须**沿用同一种走法**：连过 TCP 之后下拉框的选择可能已经
     * 被同步到设备那行，直接 connect() 会判回蓝牙——用户连的明明是 IP。
     */
    private var lastConnectManualIp = false

    /** 防止退出事件在重连窗口里触发两次。 */
    private var autoReconnecting = false

    /**
     * 这条连接活了多久（毫秒，握手那一刻记下）。
     *
     * 用来区分「用户敲了 exit」和「解释器根本起不来」：后者会
     * 「连上→立刻退出」反复循环，必须掐断，见 [rapidExitCount]。
     */
    private var connectedAtMs = 0L

    /**
     * 连续「刚连上就退出」的次数。
     *
     * 执行身份选了 root 但 `su` 被拒时，服务端每次拉起解释器都立刻死，
     * 自动重连会变成**死循环**——界面上看就是疯狂闪烁。活过
     * [RAPID_EXIT_WINDOW_MS] 就把计数清零，所以正常的 `exit` 不受影响。
     */
    private var rapidExitCount = 0

    /**
     * 连接状态下切了模式时置上目标模式，断开收尾后用它自动重连。
     * -1 表示不需要重连。
     */
    private var pendingReconnectMode: Int = -1

    /** 最近一次要连的设备，连接失败时用来决定要不要回退到配对流程。 */
    private var lastConnectTarget: BluetoothDevice? = null

    /** 这次连接是不是已经因为「没配对」回退过一次了，避免来回打转。 */
    private var bondFallbackTried = false

    /**
     * 客户端设置。
     *
     * 之前什么都没存，结果系统在后台把 App 回收一次，token、选中的设备、
     * 模式全没了，用户每次都得重填——尤其是那串 token。
     */
    private val prefs by lazy { getSharedPreferences(PREFS_NAME, MODE_PRIVATE) }

    /**
     * 正在从磁盘恢复设置。
     *
     * 恢复期间**禁止写回**——`restoreSettings()` 是一个一个设置复选框的，
     * 而每设一个都会触发它自己的监听器、监听器又调 `saveSettings()`。
     * 那一刻后面还没恢复到的项仍是布局里的 XML 默认值（`false`），
     * 于是「默认勾选」的项（隐藏音频设备、输入法收起输入框）会被
     * 一次写死成 false——表现就是「重启一次设置自己就关了」。
     */
    private var restoringSettings = false

    /** 把当前界面上的设置写回磁盘。 */
    private fun saveSettings() {
        if (restoringSettings) return
        prefs.edit()
            .putString(KEY_TOKEN, binding.tokenInput.text.toString())
            .putInt(KEY_ELEVATE, elevateChoice())
            .putBoolean(KEY_ALLOW_EMPTY, binding.allowEmptyTokenCheck.isChecked)
            .putBoolean(KEY_SHELL_MODE, binding.shellModeCheck.isChecked)
            .putBoolean(KEY_COLLAPSE_INPUT, binding.collapseInputCheck.isChecked)
            .putBoolean(KEY_HIDE_AUDIO, binding.hideAudioCheck.isChecked)
            .putString(KEY_DEVICE, selectedAddress())
            .putString(KEY_DEVICE_NAME, selectedName())
            .apply()
    }

    /**
     * IP 框只在「手动输入 IP」那一条被选中时显示。
     *
     * 选了真实设备却还摆着一个 IP 框，会让人以为连的是框里那个地址
     * ——而实际上连的是蓝牙设备，框里写什么都无关。宁可不显示。
     */
    private fun updatePeerHostVisibility() {
        val manual = binding.deviceSpinner.selectedItemPosition == MANUAL_IP_INDEX
        binding.peerHostInput.visibility = if (manual) android.view.View.VISIBLE else android.view.View.GONE
    }

    /** 当前下拉里选中的设备地址。 */
    private fun selectedAddress(): String? =
        // 减 1：第一条是「手动输入 IP」，它不在 pendingRows 里。
        pendingRows.getOrNull(binding.deviceSpinner.selectedItemPosition - 1)?.address

    /**
     * 当前下拉里选中的设备名。
     *
     * 地址**不够用**：安卓会给设备随机化蓝牙地址，同一台平板重新配对后
     * 地址就变了，只认地址的话下次启动就找不回它、悄悄退回列表第一项
     * （于是连到耳机上去、一直连接失败）。名字作为兜底。
     */
    private fun selectedName(): String? =
        // 减 1：同 selectedAddress，第一条是「手动输入 IP」。
        pendingRows.getOrNull(binding.deviceSpinner.selectedItemPosition - 1)?.name

    /** 开界面时把上次的设置放回去。 */
    private fun restoreSettings() {
        // 整个恢复过程期间不许写回，否则会拿「还没恢复到的项的默认值」
        // 覆盖磁盘上的真实值（见 restoringSettings 的说明）。
        restoringSettings = true
        try {
            binding.tokenInput.setText(prefs.getString(KEY_TOKEN, ""))
        val elev = prefs.getInt(KEY_ELEVATE, 0)
        binding.elevateSpinner.setSelection(elevates.indexOfFirst { it.first == elev }.coerceAtLeast(0))
            binding.allowEmptyTokenCheck.isChecked = prefs.getBoolean(KEY_ALLOW_EMPTY, false)
            binding.shellModeCheck.isChecked = prefs.getBoolean(KEY_SHELL_MODE, false)
            // 默认勾上：输入法弹出时把输入框收起来，竖向空间全留给终端。
            binding.collapseInputCheck.isChecked = prefs.getBoolean(KEY_COLLAPSE_INPUT, true)
            // 默认勾上：藏掉耳机 / 音箱这类不可能跑执行端的设备。
            binding.hideAudioCheck.isChecked = prefs.getBoolean(KEY_HIDE_AUDIO, true)
        } finally {
            restoringSettings = false
        }
    }

    override fun onPause() {
        super.onPause()
        // token 是手打的，没有变更回调可挂，就在离开界面时统一存一次。
        saveSettings()
    }

    /** 用户是否允许 token 留空（服务端没设 token 时需要）。 */
    private fun allowEmptyToken(): Boolean = binding.allowEmptyTokenCheck.isChecked

    /** 本次会话已完成的命令条数，只用于在输出里编号。 */
    private var execCount: Int = 0

    private val permissionRequest = 1001

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        // 终端视图：它自己解析 ANSI、维护屏幕缓冲。
        // 按键直接变成远端 stdin 的字节（不做行缓冲），尺寸变化上报给服务端。
        // 只有**常驻 shell（PTY）**才把按键直接当 stdin 送过去。
        //
        // exec 模式每条命令一个进程，压根没有「会话的标准输入」这种东西；
        // 硬发 Stdin 的话服务端会回一句「no running command with that id」，
        // 点几下终端屏幕就被这些错误刷满、真正的输出反而被顶出去了
        // （看起来就是「漏字」）。exec 模式下用下方的输入框发整条命令。
        binding.terminalView.onInput = { bytes ->
            if (grantedMode == MODE_SHELL) link?.sendRaw(bytes)
        }
        // 只在**常驻 shell（PTY）**时才上报窗口尺寸：exec 模式每条命令一个进程、
        // 没有伪终端，尺寸无处可用。以前无条件发，服务端把它当非法请求，
        // 屏幕上就刷「unexpected RESIZE message」。
        binding.terminalView.onResize = { cols, rows ->
            if (grantedMode == MODE_SHELL) link?.sendResize(cols, rows)
        }
        binding.terminalView.startBlink()
        // 终端拿到焦点 = 用户正在里面打字，这时行式输入面板是多余的，
        // 而且它占着的竖向空间正是终端最需要的。
        // 界面收放由**输入法状态**驱动，不是终端焦点：弹着键盘就说明用户
        // 正在往终端里打字，这时候设置区和行式输入框都该让位。
        // 有些 ROM 会忽略清单里的 adjustResize，改成整体上推——结果就是正在
        // 编辑的输入框被推出屏幕。代码里再声明一次，能救回一部分机型。
        window.setSoftInputMode(android.view.WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
        watchIme()
        hideContentWhileEditing()
        // 点终端（或传输面板）= 我不想再编辑设置了，把内容区还回来。
        binding.contentArea.setOnClickListener { endEditingSettings() }
        setupKeyRow()
        // 勾上「允许 token 为空」时给个提示，免得对着 --token 启动的服务端干瞪眼。
        binding.allowEmptyTokenCheck.setOnCheckedChangeListener { _, checked ->
            if (checked) toast(getString(R.string.empty_token_ok))
            saveSettings()
        }
        // 输入框的收起策略：开关一变就立刻按当前输入法状态重算。
        binding.collapseInputCheck.setOnCheckedChangeListener { _, _ ->
            saveSettings()
            updateInputPanelVisibility()
        }
        // 音频设备过滤：开关一变就重建列表，立刻见效。
        binding.hideAudioCheck.setOnCheckedChangeListener { _, _ ->
            saveSettings()
            if (adapter != null) showDevices()
        }

        // 把上次的设备 / token / 模式恢复回来（必须在 refreshDevices 之前，
        // 否则下拉已经建好了，选中项找不回去）。
        //
        // **身份下拉框的适配器必须先装好**：restoreSettings 里要 setSelection，
        // 没有适配器时那是空操作，用户上次选的 root/Shizuku 会既显示不出来、
        // 也连不上去，还会被随后的初始回调覆盖成「普通」。
        setupElevateSpinner()
        restoreSettings()
        binding.deviceSpinner.onItemSelectedListener =
            object : android.widget.AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: android.widget.AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long,
                ) {
                    saveSettings()
                    // 换了目标设备，下面那行「目标设备信息」要跟着变。
                    updateTargetInfo()
                    // IP 框只对「手动输入 IP」那条有意义——选了真实设备就
                    // 收起来，否则会让人以为连的是框里那个地址。
                    updatePeerHostVisibility()
                }

                override fun onNothingSelected(parent: android.widget.AdapterView<*>?) = Unit
            }

        // 打开界面时先按当前选择摆一次。
        updatePeerHostVisibility()

        // 这一行能显示出来，就说明 libbshell_android.so 加载成功、JNI 调通了。
        // 版本号并进这一行（标题已经去掉，不再单占一行）——报问题的时候
        // 一眼就能看出装的是哪一版。
        binding.protocolText.text =
            "v" + appVersion() + " · " +
                getString(R.string.protocol_version, BshNative.nativeProtocolVersion())

        adapter = BluetoothAdapter.getDefaultAdapter()
        if (adapter == null) {
            setStatus(getString(R.string.no_adapter))
            binding.connectButton.isEnabled = false
        } else {
            refreshDevices()
        }

        binding.refreshButton.setOnClickListener { toggleScan() }
        binding.menuButton.setOnClickListener { showSettingsMenu(it) }
        // 状态栏点一下也能看完整会话信息：那两行字是被截断的，
        // 用户自然想点开看看全文。
        binding.protocolText.setOnClickListener { showSessionInfo() }
        binding.statusText.setOnClickListener { showSessionInfo() }

        setupTransfer()
        restoreTransferSettings()
        setupTabs()
        // 走带守卫的入口：直接调 handleAutoTransfer 的话，紧接着的 onResume
        // 会再处理一遍同一个意图，一次命令跑两次（实测确实出现了两条日志）。
        maybeHandleAutoTransfer()
        registerLinkReceiver()
        updateScanButton()
        binding.connectButton.setOnClickListener { toggleConnection() }
        binding.sendButton.setOnClickListener { sendCommand() }
        binding.cancelButton.setOnClickListener { cancelCommand() }

        // 常驻 shell 是一个长驻进程，服务端拿不到「单条命令结束」的时刻，
        // 所以超时对它不适用。与其让输入框默默无效，不如直接禁用并说明原因。
        binding.shellModeCheck.setOnCheckedChangeListener { _, _ ->
            updateTimeoutField()
            saveSettings()
            onModeToggled()
        }
        binding.unlimitedTimeoutCheck.setOnCheckedChangeListener { _, _ -> updateTimeoutField() }
        updateTimeoutField()

        requestBluetoothPermissionsIfNeeded()
        updateButtons()
    }

    private fun updateTimeoutField() {
        val shell = binding.shellModeCheck.isChecked
        val unlimited = binding.unlimitedTimeoutCheck.isChecked
        binding.unlimitedTimeoutCheck.isEnabled = !shell
        binding.timeoutInput.isEnabled = !shell && !unlimited
        binding.timeoutInput.hint = getString(
            when {
                shell -> R.string.timeout_hint_shell
                unlimited -> R.string.timeout_hint_unlimited
                else -> R.string.timeout_hint
            }
        )
    }

    /**
     * 超时值的三种含义，和线协议一致：
     *
     * * 勾了「不限超时」-> `-1`，永远不超时（协议里的 `TIMEOUT_NONE`）
     * * 输入框留空 -> `0`，用服务端默认值
     * * 输入数字 -> 该毫秒数
     *
     * 服务端如果配了 `--max-timeout-ms`，那是硬上限，连「不限」也会被压到上限。
     */
    private fun selectedTimeoutMs(): Int {
        if (binding.unlimitedTimeoutCheck.isChecked) return -1
        return binding.timeoutInput.text.toString().toIntOrNull() ?: 0
    }

    override fun onDestroy() {
        runCatching { unregisterReceiver(receiver) }
        runCatching { adapter?.cancelDiscovery() }
        ui.removeCallbacks(bondTimeout)
        link?.close()
        link = null
        super.onDestroy()
    }

    // -----------------------------------------------------------------------
    // 权限
    // -----------------------------------------------------------------------

    /** Android 12 起连接蓝牙需要运行时权限。 */
    private fun requiredPermissions(): List<String> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return emptyList()
        return listOf(
            Manifest.permission.BLUETOOTH_CONNECT,
            Manifest.permission.BLUETOOTH_SCAN,
        )
    }

    private fun requestBluetoothPermissionsIfNeeded() {
        val missing = requiredPermissions().filter {
            checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED
        }
        if (missing.isNotEmpty()) {
            requestPermissions(missing.toTypedArray(), permissionRequest)
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != permissionRequest) return
        val denied = grantResults.any { it != PackageManager.PERMISSION_GRANTED }
        if (denied) {
            setStatus(getString(R.string.permission_denied))
        } else {
            refreshDevices()
        }
    }

    // -----------------------------------------------------------------------
    // 设备列表
    // -----------------------------------------------------------------------

    @SuppressLint("MissingPermission")
    private fun refreshDevices() {
        val a = adapter ?: return
        if (!hasConnectPermission()) {
            setStatus(getString(R.string.need_permission))
            return
        }
        devices = try {
            a.bondedDevices?.toList().orEmpty().sortedBy { it.name ?: it.address }
        } catch (e: SecurityException) {
            emptyList()
        }
        showDevices()
    }

    /**
     * 把「已配对」和「扫描到的未配对设备」合成一份列表。
     *
     * 未配对的排后面并标注出来——选中它点「连接」会自动先配对。
     */
    @SuppressLint("MissingPermission")
    /**
     * 这台设备当前用的 IP；不知道就返回空串（界面那一格留空）。
     *
     * **只在确实知道时返回**：必须是**当前连着的**那台，而且链路是 TCP。
     * 执行端只在自己报过地址之后我们才知道它的 IP——没连过就是不知道。
     * 显示成别的设备的 IP 比不显示更糟：用户会照着它去连错的机器（踩过）。
     */
    private fun deviceIpFor(addr: String): String {
        if (link?.connected != true) return ""
        if (addr != connectedDeviceAddr) return ""
        return link?.linkHost().orEmpty()
    }

    private fun showDevices() {
        val rows = mutableListOf<BluetoothDevice>()
        // 名字和「地址 + 配对状态」分成两条，交给 item_device.xml 分两行画。
        // 以前是拼成一个带 `\n` 的字符串塞给系统的单行布局，第二行会被裁掉一截。
        val names = mutableListOf<String>()
        val details = mutableListOf<String>()
        // 每行**右边**那个 IP。空的就留空——见 deviceIpFor 的说明。
        val ips = mutableListOf<String>()
        val hideAudio = binding.hideAudioCheck.isChecked

        // **第一条永远是「手动输入 IP」。**
        //
        // 它不占 rows（那里只放真实的蓝牙设备），位置固定在第 0 条——
        // selectedDevice() 靠这个位置判断「用户要按 IP 连、不碰蓝牙」。
        names += getString(R.string.device_manual_ip)
        details += getString(R.string.device_manual_hint)
        ips += ""

        for (device in devices) {
            // 音频设备（耳机 / 音箱 / 车载音响）不可能跑命令执行端，
            // 默认藏起来，列表能短一大截。
            if (hideAudio && isAudioDevice(device)) continue
            rows += device
            names += device.name ?: getString(R.string.unnamed_device)
            details += "${device.address}   ${getString(R.string.tag_paired)}"
            ips += deviceIpFor(device.address)
        }
        for (device in discovered.values) {
            if (hideAudio && isAudioDevice(device)) continue
            rows += device
            names += device.name ?: getString(R.string.unnamed_device)
            details += "${device.address}   ${getString(R.string.tag_unpaired)}"
            ips += deviceIpFor(device.address)
        }

        val previous = (binding.deviceSpinner.selectedItem as? String)
        pendingRows = rows
        // 记下来：连上之后要往列表头上插一条「已连接」，插的那份必须用
        // **同一个** DeviceAdapter 画，否则整行会退回系统的单行布局。
        lastNames = names.toList()
        lastDetails = details.toList()
        lastIps = ips.toList()
        binding.deviceSpinner.adapter = DeviceAdapter(names, details, ips)
        // 列表重建后选择项可能变了，IP 框显隐重算一次。
        updatePeerHostVisibility()
        // 尽量保住用户原来选中的那台，扫描到新设备时列表会重建。
        var keep = names.indexOf(previous)
        if (keep < 0) {
            // 下拉里文字对不上了（列表重建、设备改名），先按**地址**找回上次那台；
            // 地址也不行就按**名字**找——平板重新配对后地址会变，名字通常还在。
            val savedAddr = prefs.getString(KEY_DEVICE, null)
            val savedName = prefs.getString(KEY_DEVICE_NAME, null)
            if (savedAddr != null) keep = rows.indexOfFirst { it.address == savedAddr }
            if (keep < 0 && savedName != null) keep = rows.indexOfFirst { it.name == savedName }
            // **找不到就必须说出来**。以前是静默退回列表第一项，结果用户点「连接」
            // 会连到列表里第一个设备上（实测连到了耳机），一直失败还不知道为什么。
            if (keep < 0 && (!savedAddr.isNullOrEmpty() || !savedName.isNullOrEmpty())) {
                val wanted = savedName ?: savedAddr.orEmpty()
                setStatus(getString(R.string.saved_device_missing, wanted))
            }
        }
        if (keep >= 0) binding.deviceSpinner.setSelection(keep)

        if (rows.isEmpty()) {
            // 全被过滤掉和真的没设备，是两回事，提示要说清楚。
            val filteredAll = (devices.isNotEmpty() || discovered.isNotEmpty())
            setStatus(
                getString(
                    if (filteredAll) R.string.all_devices_filtered else R.string.no_devices
                )
            )
        }
    }

    /**
     * 是不是音频设备（耳机 / 音箱 / 车载音响）。
     *
     * 用 BluetoothClass 的**主设备类**判断：这些设备只会跑 A2DP/HFP 之类的
     * 音频协议，不可能提供 SPP 命令服务，列在候选里只会干扰选择。
     */
    @SuppressLint("MissingPermission")
    private fun isAudioDevice(device: BluetoothDevice): Boolean = try {
        device.bluetoothClass?.majorDeviceClass ==
            android.bluetooth.BluetoothClass.Device.Major.AUDIO_VIDEO
    } catch (e: SecurityException) {
        false
    }

    /** 和下拉框一一对应的设备表。 */
    private var pendingRows: List<BluetoothDevice> = emptyList()

    /**
     * 开始/停止扫描附近设备。
     *
     * 和手机连手环是一回事：手环要先进入可被发现状态，这边扫描才看得到。
     * 执行端界面上有「允许被发现」按钮。
     */
    @SuppressLint("MissingPermission")
    private fun toggleScan() {
        val a = adapter ?: return
        if (!hasConnectPermission()) {
            requestBluetoothPermissionsIfNeeded()
            return
        }
        if (scanning) {
            runCatching { a.cancelDiscovery() }
            scanning = false
            updateScanButton()
            return
        }
        // 每次重新扫描都从干净的开始，免得列表越堆越长。
        discovered.clear()
        refreshDevices()
        if (!a.startDiscovery()) {
            setStatus(getString(R.string.scan_failed))
            return
        }
        scanning = true
        updateScanButton()
        setStatus(getString(R.string.scanning))
    }

    /** 收扫描/配对广播。界面活着的时候注册，销毁时注销。 */
    private fun registerLinkReceiver() {
        val filter = IntentFilter().apply {
            addAction(BluetoothDevice.ACTION_FOUND)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_STARTED)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_FINISHED)
            addAction(BluetoothDevice.ACTION_BOND_STATE_CHANGED)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            // 必须用 EXPORTED：这些广播是 **com.android.bluetooth 那个进程**发的，
            // 不是 system_server 发的，用 NOT_EXPORTED 会被直接挡掉，
            // 表现就是扫描能启动但永远收不到「扫描完成」。
            // 它们都是受保护的系统广播，只有系统能发，所以 EXPORTED 没有安全风险。
            registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(receiver, filter)
        }
    }

    private fun updateScanButton() {
        binding.refreshButton.text =
            getString(if (scanning) R.string.scan_stop else R.string.scan_start)
    }

    /** `getParcelableExtra` 在 33 之后换了签名，这里统一一下。 */
    @Suppress("DEPRECATION")
    private fun Intent.bluetoothDevice(): BluetoothDevice? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
        } else {
            getParcelableExtra(BluetoothDevice.EXTRA_DEVICE)
        }

    private fun hasConnectPermission(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED
    }

    // -----------------------------------------------------------------------
    // 连接 / 断开
    // -----------------------------------------------------------------------

    private fun toggleConnection() {
        if (link != null) {
            disconnect()
            return
        }
        // **先看是不是「手动输入 IP」。**
        //
        // 这条不碰蓝牙：不用选设备、也不需要蓝牙权限（有些机器上蓝牙
        // 干脆是关着的）。以前这里先检查 selectedDevice()，手动那条永远
        // 返回 null，于是每次都弹「请选择一个配对设备」。
        if (binding.deviceSpinner.selectedItemPosition == MANUAL_IP_INDEX) {
            connect()
            return
        }
        if (!hasConnectPermission()) {
            requestBluetoothPermissionsIfNeeded()
            return
        }
        val device = selectedDevice()
        if (device == null) {
            toast(getString(R.string.pick_device_first))
            return
        }
        if (!allowEmptyToken() && binding.tokenInput.text.toString().isBlank()) {
            toast(getString(R.string.token_required))
            return
        }

        // 没配对的设备**直接连**，不再先弹配对框。
        //
        // 执行端是用不安全通道监听的，所以未配对也能连上——这对无头设备
        // （电视盒子、车机、开发板）是唯一可行的路：那种机器上没人能点
        // 系统弹出的配对确认框。真的连不上（对端要的是安全通道）时，
        // 连接失败的处理里会回退到配对流程。
        if (device.bondState != BluetoothDevice.BOND_BONDED) {
            setStatus(getString(R.string.connecting_no_pair, device.name ?: device.address))
        }
        lastConnectTarget = device
        bondFallbackTried = false
        connectTo(device)
    }

    /** 发起配对，成功后由广播回调接着连接。 */
    @SuppressLint("MissingPermission")
    private fun requestBond(device: BluetoothDevice) {
        pendingDevice = device
        setStatus(getString(R.string.bonding, device.name ?: device.address))
        ui.removeCallbacks(bondTimeout)
        ui.postDelayed(bondTimeout, BOND_TIMEOUT_MS)
        val started = runCatching { device.createBond() }.getOrDefault(false)
        if (!started) {
            ui.removeCallbacks(bondTimeout)
            pendingDevice = null
            setStatus(getString(R.string.bond_failed))
        }
    }

    private fun disconnect() {
        // close() 会走到 onDisconnected，那儿再刷新按钮。
        link?.close()
        setStatus(getString(R.string.disconnecting))
    }

    /**
     * 真正建立连接（设备必须已经配对）。
     *
     * @param clearOutput 是否清空输出区。连接状态下切换模式触发的自动重连会传 false，
     *   好让用户看到「正在切换模式」那行说明和之前的输出。
     */
    private fun connectTo(device: BluetoothDevice, clearOutput: Boolean = true) {
        if (!hasConnectPermission()) {
            requestBluetoothPermissionsIfNeeded()
            return
        }
        // 配对刚完成的话，系统那边的设备名可能才更新过来，刷一下列表。
        refreshDevices()

        val token = binding.tokenInput.text.toString()
        if (!allowEmptyToken() && token.isBlank()) {
            toast(getString(R.string.token_required))
            return
        }

        if (clearOutput) {
            binding.terminalView.clear()
        }
        execCount = 0
        lastCommandId = -1
        requestedMode = selectedMode()
        val transport = chooseTransport(device)
        if (transport == null) {
            setStatus(getString(R.string.transport_need_wifi))
            return
        }
        // 设备身份从**蓝牙设备**取，和这次走哪条链路无关：
        // 走 WiFi 时界面照样显示「Xiaomi 13  DC:6A:...」，而不是一串 IP。
        // 没有 BLUETOOTH_CONNECT 时读名字会抛，退回地址（地址一定拿得到）。
        val deviceName = runCatching { device.name }.getOrNull().orEmpty()
        // 状态栏显示**设备**，不是 IP：用户选的是设备，链路是次要信息。
        setStatus(
            getString(
                R.string.connecting,
                if (deviceName.isNotBlank()) deviceName else device.address,
            )
        )

        val created = ShellLink(
            transport,
            deviceName,
            device.address,
            token,
            requestedMode,
            elevateChoice(),
            // 视图的实际列数/行数：**必须这时候给**，服务端握完手就建 PTY 了。
            binding.terminalView.terminalCols(),
            binding.terminalView.terminalRows(),
            this,
        )
        link = created
        created.start()
        updateButtons()
        lastConnectManualIp = false
    }

    /** 自动重连用：沿用当前下拉框里选中的设备。 */
    private fun connect(clearOutput: Boolean = true) {
        // 下拉第一条是「手动输入 IP」：不走蓝牙，直接用它下面填的地址。
        if (binding.deviceSpinner.selectedItemPosition == MANUAL_IP_INDEX) {
            connectToManualIp(clearOutput)
            return
        }
        val device = selectedDevice() ?: return
        connectTo(device, clearOutput)
    }

    /**
     * 用「手动输入 IP」那条连：**不走蓝牙，直接 TCP**。
     *
     * 执行端两条通道跑的是同一套协议，所以这样连上去之后和蓝牙完全一样
     * ——只是不需要先配对、也不需要蓝牙开着。
     */
    private fun connectToManualIp(clearOutput: Boolean = true) {
        val host = binding.peerHostInput.text.toString().trim()
        if (host.isEmpty()) {
            toast(getString(R.string.device_manual_need_ip))
            return
        }
        val token = binding.tokenInput.text.toString()
        if (!allowEmptyToken() && token.isBlank()) {
            toast(getString(R.string.token_required))
            return
        }
        if (clearOutput) binding.terminalView.clear()
        execCount = 0
        lastCommandId = -1
        requestedMode = selectedMode()
        setStatus(getString(R.string.connecting, host))
        // 没有蓝牙设备可显示，地址本身就是这台设备的标识。
        val created = ShellLink(
            TcpTransport(host, wifiTerminalPort),
            "",
            host,
            token,
            requestedMode,
            elevateChoice(),
            // 同上：尺寸随握手一起报，PTY 才能按视图的宽度建。
            binding.terminalView.terminalCols(),
            binding.terminalView.terminalRows(),
            this,
        )
        link = created
        created.start()
        lastConnectManualIp = true
        updateButtons()
    }

    /**
     * 连接状态下拨动「常驻 shell」开关时的处理。
     *
     * 会话模式是握手时定下的，中途改不了，所以这里**用新模式重连一次**——
     * 从用户角度看，就是拨一下开关就切过去了。
     *
     * 断开是在读取线程里收尾的，所以把目标模式记在 [pendingReconnectMode]，
     * 等 onDisconnected 再重连。这里不比较「新的是不是和当前一样」：连拨两次
     * 时第二次会覆盖掉第一次的目标，最后按当前勾选状态重连，不会出现界面和
     * 实际模式对不上的情况。
     */
    private fun onModeToggled() {
        val current = link ?: return   // 没连上时只记下勾选状态，下次连接时用
        pendingReconnectMode = selectedMode()
        appendSystem(getString(R.string.out_switching_mode, modeLabel(pendingReconnectMode)))
        setStatus(getString(R.string.switching_mode))
        current.close()
    }

    private fun selectedMode(): Int =
        if (binding.shellModeCheck.isChecked) MODE_SHELL else MODE_EXEC

    private fun modeLabel(mode: Int): String = getString(
        if (mode == MODE_SHELL) R.string.mode_name_shell else R.string.mode_name_exec
    )

    private fun selectedDevice(): BluetoothDevice? {
        // **减 1**：下拉第一条是「手动输入 IP」，它不在 pendingRows 里。
        // 不减的话每次都会拿错一台——选第二台时拿到的是第一台，
        // 而选第一台时拿到的是列表里那台真实设备（看着"对"，其实错位了）。
        val index = binding.deviceSpinner.selectedItemPosition - 1
        // 用下拉框真正对应的那张表：它同时包含已配对和扫描到的未配对设备。
        return pendingRows.getOrNull(index)
    }

    private fun updateButtons() {
        val connected = link?.connected == true
        binding.connectButton.text = getString(
            if (link == null) R.string.connect else R.string.disconnect
        )
        binding.sendButton.isEnabled = connected
        binding.cancelButton.isEnabled = connected
        binding.sendButton.text = getString(R.string.send)
    }

    // -----------------------------------------------------------------------
    // 命令
    // -----------------------------------------------------------------------

    private fun sendCommand() {
        val current = link ?: return
        val command = binding.commandInput.text.toString()
        if (command.isBlank()) return
        // shell 模式下 PTY 自己就把命令回显了，我们再写一遍会重复（而且
        // 那是远端的屏幕，不该我们写）——只在 exec 模式才留这条回显。
        if (grantedMode != MODE_SHELL) {
            append(getString(R.string.out_command, command))
        }
        lastCommandId = current.sendCommand(command, selectedTimeoutMs())
        binding.commandInput.setText("")
    }

    private fun cancelCommand() {
        val current = link ?: return
        if (lastCommandId >= 0) {
            current.cancel(lastCommandId)
            appendSystem(getString(R.string.out_cancel_sent, lastCommandId))
        }
    }

    // -----------------------------------------------------------------------
    // ShellLink.Listener（从读取线程回调，都要切回 UI 线程）
    // -----------------------------------------------------------------------

    override fun onHandshake(mode: Int, summary: String) {
        // **这里是「真的连上了」的那一刻**（Listener 没有 onConnected）。
        // 记下实际连上的那台设备——之前「目标设备」显示的是下拉框里选中的
        // 那台，跟实际连的可以完全不是一台（实测显示成平板、实际连的是手机）。
        //
        // 设备身份的优先级：**服务端自己报的** > 蓝牙设备 > 地址。
        //
        // 用 IP 直连时 link 里根本没有设备身份（名字是空、地址是 IP），
        // 这时候靠执行端在 NetInfo 里报上来的那份，设备行才能显示成
        // 「Xiaomi 13  DC:6A:...」而不是一串 IP。
        connectedDeviceName = sequenceOf(
            peerReportedName,
            link?.peerName().orEmpty(),
        ).firstOrNull { it.isNotBlank() } ?: link?.peerAddress()
        connectedDeviceAddr = sequenceOf(
            peerReportedAddress,
            link?.peerAddress().orEmpty(),
        ).firstOrNull { it.isNotBlank() }
        ui.post {
            // 下拉框是「要连哪台」的控件，它跟实际连上的必须一致——
            // 不一致的话，用户按一下「断开」再按「连接」就会连到**另一台**
            // 设备上去，而且看不出任何异常。
            syncSpinnerToConnected()
            updateTargetInfo()
        }
        ui.post {
            grantedMode = mode
            connectedAtMs = android.os.SystemClock.elapsedRealtime()
            // 新会话开始：上一个会话留下的半截转义序列 / 半截 UTF-8 都要丢掉，
            // 否则新解释器的第一行输出就可能被吃掉或拼成乱码。
            binding.terminalView.dropPendingInput()
            // 连上就传：握完手才能真正开始发文件。
            // **方向要跟着走**——以前这里硬编码 `true`，于是用 adb 发起的
            // 下载会去试着上传，而上传又没有本地文件，结果静默什么都不做。
            if (pendingTransferAfterConnect) {
                pendingTransferAfterConnect = false
                val up = pendingIsUpload
                Log.i(TAG, "BSH_CONNECT handshake done, starting transfer upload=$up")
                ui.postDelayed({ startTransfer(up) }, 300)
            }
            // 模式一变，输入面板该不该收也跟着变（exec 模式必须留着）。
            updateInputPanelVisibility()
            // 完整信息存一份。PTY 模式下它不能写进终端（会被远端 shell 的
            // 提示符盖掉），只塞进单行状态栏又会被省略号截断——所以留一份
            // 给「会话信息」对话框看。
            lastSessionInfo = renderHandshake(mode, summary)
            val fields = parseHandshake(summary)
            // 状态行统一成三段：**连接状态；终端/会话；服务端版本**。
            // 两种模式用同一套格式，用户连上哪种都一眼看得懂这行在说什么。
            // 工作目录不塞进来了（太长会被省略号截断），它在「会话信息」里。
            val modeLabel = getString(
                if (mode == MODE_SHELL) R.string.mode_label_shell else R.string.mode_label_exec
            )
            // 只留**版本号**：服务端报的是 `bsh-androidd 1.43.9` 这种，
            // 「安卓 / 命令行」这些字样对用户没意义，位置又窄。
            val server = versionOnly(fields["server"]) ?: getString(R.string.server_unknown)
            if (mode == MODE_SHELL) {
                // **PTY 会话里绝不能从本地往终端屏幕上写自己的文字。**
                //
                // 终端是远端 shell 的屏幕，它不知道我们写过什么——它的光标还在
                // 老地方，接下来 shell 的输出会直接盖在我们的字上，看起来就是
                // 两行文字叠在一起（实测踩过）。
                //
                // 但用户需要知道「这次连的是 WiFi 还是蓝牙」这类环境信息，
                // 所以不本地写，而是**让远端自己打**：把一条 `echo` 送进 PTY，
                // 输出顺序由远端决定，永远不会重叠。见 [printShellBanner]。
                setStatus(getString(R.string.connected_line, modeLabel, server))
                binding.terminalView.post {
                    // 排在 RESIZE 后面：远端先知道行宽，横幅才能按宽度排版。
                    printShellBanner(summary)
                }
            } else {
                // exec 模式没有 PTY，终端屏幕上只有我们的文字，写进去没问题。
                append(renderHandshake(mode, summary))
                setStatus(getString(R.string.connected_line, modeLabel, server))
            }
            if (mode != requestedMode) {
                // 服务端强制了模式：必须说出来，不然用户会以为开关坏了。
                appendSystem(
                    getString(
                        R.string.out_mode_forced,
                        getString(if (requestedMode == MODE_SHELL) R.string.mode_name_shell else R.string.mode_name_exec),
                        getString(if (mode == MODE_SHELL) R.string.mode_name_shell else R.string.mode_name_exec),
                    ) + "\n"
                )
            }
            updateButtons()
            // 把当前终端尺寸告诉服务端，PTY 才能按实际行列数排版。
            // 必须在握手之后发：之前会话还没建起来。
            binding.terminalView.post {
                link?.sendResize(binding.terminalView.terminalCols(), binding.terminalView.terminalRows())
            }
        }
    }

    override fun onOutput(id: Int, bytes: ByteArray, isError: Boolean) {
        ui.post {
            // 直接把字节喂给终端视图：它自己解析 ANSI，也不做任何有损解码。
            // stderr 不加前缀——PTY 会话里两路本来就已经合并成一路了，
            // 往屏幕里插一行「[stderr]」反而会破坏终端程序的排版。
            binding.terminalView.feed(bytes)
        }
    }

    override fun onExit(id: Int, code: Int, flags: Int) {
        // **shell 模式下的 Exit 只有一个来源：解释器退出。**
        //
        // shell 会话里命令是直接写进 PTY 的，没有「每条命令一个退出码」这回事，
        // 所以服务端只在解释器死掉（读到 EOF/EIO）时发这个 —— 正是用户敲了
        // `exit` 的场景。这时候连接还在，但管道里已经没人接命令了，必须
        // 断开重连，否则用户对着死屏幕敲什么都没反应（实测症状）。
        if (grantedMode == MODE_SHELL) {
            ui.post { onRemoteShellExited() }
            return
        }
        ui.post {
            execCount++
            val note = when {
                flags and EventCodec.FLAG_TIMED_OUT != 0 -> getString(R.string.flag_timeout)
                flags and EventCodec.FLAG_KILLED != 0 -> getString(R.string.flag_killed)
                else -> ""
            }
            append(getString(R.string.out_exit, code, note, execCount))
        }
    }

    override fun onFailure(id: Int, code: Int, message: String) {
        ui.post {
            if (code == ERROR_UNAUTHORIZED) {
                // **token 错就说 token 错。**
                // 以前这里混在「连接断开」里一起报，最后用户看到的是
                // 「bt socket closed」这种技术细节，根本看不出是自己 token 填错了。
                authExplained = true
                setStatus(getString(R.string.token_rejected))
                appendSystem(getString(R.string.token_rejected))
            } else {
                appendSystem(getString(R.string.out_error, code, message))
            }
        }
    }

    override fun onProtocolError(message: String) {
        ui.post { appendSystem(getString(R.string.out_protocol_error, message)) }
    }

    override fun onRetrying(attempt: Int, total: Int) {
        ui.post { setStatus(getString(R.string.connecting_retry, attempt, total)) }
    }

    override fun onDisconnected(result: ShellLink.Disconnect) {
        Log.i(TAG, "BSH_CONNECT disconnected reasonRes=${result.reasonRes} detail=${result.detail} attempts=${result.attempts}")
        // 握手被拒时已经给过明确原因了（比如 token 不对）。这时候再拿
        // 「socket closed」去覆盖状态栏，只会把真正的原因冲掉。
        val alreadyExplained = authExplained
        authExplained = false
        connectedDeviceName = null
        connectedDeviceAddr = null
        ui.post { updateTargetInfo() }
        ui.post {
            if (alreadyExplained) return@post
            // 连不上 + 还没配对：**回退到配对流程**。
            //
            // 正常情况下未配对设备走不安全通道直接就能连上（无头执行端就是
            // 靠这个）。但要是对端跑的是安全通道、或者 ROM 强制要求先配对，
            // 直连就会失败——这时候总得给用户一条路，那就是去点一次配对框。
            val bondTarget = lastConnectTarget
            if (result.reasonRes == R.string.reason_connect_failed &&
                bondTarget != null &&
                bondTarget.bondState != BluetoothDevice.BOND_BONDED &&
                !bondFallbackTried
            ) {
                bondFallbackTried = true
                append(getString(R.string.out_unpaired_fallback))
                requestBond(bondTarget)
                return@post
            }

            // 重试用尽时必须说清「已尝试 N 次」，不能只丢一句连接失败——
            // 否则用户不知道我们其实已经重试过了。
            val reasonText = if (
                result.attempts > 1 && result.reasonRes == R.string.reason_connect_failed
            ) {
                getString(R.string.reason_connect_failed_after_retries, result.attempts)
            } else {
                getString(result.reasonRes)
            }
            val reason = reasonText +
                result.detail?.takeIf { it.isNotBlank() }?.let { "（$it）" }.orEmpty()
            // 自动重连时是我们自己关的这条连接（为了换一个解释器），
            // 再打一行「已断开：已主动断开」纯属噪音——上一行已经说清楚了。
            if (!autoReconnecting) {
                append(getString(R.string.out_disconnected, reason))
            }
            setStatus(getString(R.string.disconnected_status, reason))
            link = null
            lastCommandId = -1
            updateButtons()

            // 连接时切了模式：断开收尾完成后，用新模式自动重连一次。
            val target = pendingReconnectMode
            pendingReconnectMode = -1
            if (target >= 0) {
                requestedMode = target
                connect(clearOutput = false)
            }
        }
    }

    // -----------------------------------------------------------------------
    // 小工具
    // -----------------------------------------------------------------------

    /**
     * 把 Rust 引擎给的握手信息渲染成中文。
     *
     * 引擎发的是一串 `key=value` 行（`version=1`、`shell=cmd.exe` …），
     * 这里翻译成中文标签，所以界面上不会出现英文散文。
     * 万一格式不认识，就原样显示，至少不会丢信息。
     */
    private fun renderHandshake(mode: Int, summary: String): String {
        val fields = parseHandshake(summary)
        if (fields.isEmpty()) {
            return getString(R.string.out_connected) + summary + "\n"
        }

        val text = StringBuilder(getString(R.string.out_connected))
        fields["version"]?.let { text.append(getString(R.string.info_version, it)).append('\n') }
        fields["server"]?.let { text.append(getString(R.string.info_server, it)).append('\n') }
        fields["os"]?.let { text.append(getString(R.string.info_os, it)).append('\n') }
        text.append(
            getString(
                R.string.info_mode,
                getString(if (mode == MODE_SHELL) R.string.mode_shell else R.string.mode_exec)
            )
        ).append('\n')
        fields["shell"]?.let { text.append(getString(R.string.info_shell, it)).append('\n') }
        fields["cwd"]?.let { text.append(getString(R.string.info_cwd, it)).append('\n') }

        // 服务端有权强制模式。如果它没听我们的请求，必须说出来——
        // 否则用户勾了「常驻 shell」却发现 cd 不保留，会以为 App 坏了。
        if (mode != requestedMode) {
            text.append(
                getString(
                    R.string.out_mode_forced,
                    getString(if (requestedMode == MODE_SHELL) R.string.mode_name_shell else R.string.mode_name_exec),
                    getString(if (mode == MODE_SHELL) R.string.mode_name_shell else R.string.mode_name_exec)
                )
            )
        }
        return text.toString()
    }

    /** 把 `key=value` 字段串拆成表。 */
    /**
     * 从 `"bsh-androidd 1.43.9"` 里只取版本号 `"1.43.9"`。
     *
     * 认第一个像版本号的词（`1.43.9` / `27` 这种）。认不出来就返回 null，
     * 让调用方用兜底文字——**宁可写「服务端」也不要写半截名字**。
     */
    private fun versionOnly(server: String?): String? {
        val raw = server?.trim().orEmpty()
        if (raw.isEmpty()) return null
        return raw.split(' ', '\t')
            .firstOrNull { token -> token.matches(Regex("""v?\d+(\.\d+)*""")) }
            ?.removePrefix("v")
            ?: null
    }

    private fun parseHandshake(summary: String): LinkedHashMap<String, String> {
        val fields = LinkedHashMap<String, String>()
        for (line in summary.lineSequence()) {
            val separator = line.indexOf('=')
            if (separator > 0) {
                fields[line.substring(0, separator)] = line.substring(separator + 1)
            }
        }
        return fields
    }

    /**
     * 在 PTY 会话里打印环境横幅——**由远端解释器自己打**，不是本地写屏幕。
     *
     * 为什么不能本地写：终端那块屏幕属于远端 shell，我们的字写在它的光标
     * 之外，两边对「光标在哪」的理解立刻分叉，用户下一次敲键就压在横幅上
     * （实测踩过）。把一条 `echo` 送进 PTY 就没这个问题：输出顺序完全由
     * 远端决定，永远排在提示符后面。
     *
     * 内容里最要紧的是**链路类型**（`tcp 192.168.10.7:8900` 还是
     * `bt DC:6A:...`）——用户要的「到底走的 WiFi 还是蓝牙」就是它。
     */
    private fun printShellBanner(summary: String) {
        val current = link ?: return
        val fields = parseHandshake(summary)
        val server = fields["server"] ?: getString(R.string.server_unknown)
        val first = getString(R.string.term_banner_link, current.linkLabel(), server)
        val second = getString(
            R.string.term_banner_env,
            fields["os"] ?: getString(R.string.server_unknown),
            fields["shell"] ?: getString(R.string.server_unknown),
            elevateShortName(elevateChoice()),
            fields["cwd"] ?: "",
        ).trimEnd(' ', '·')
        val modeLabel = getString(
            if (requestedMode == MODE_SHELL) R.string.mode_label_shell else R.string.mode_label_exec
        )
        val third = getString(R.string.term_banner_mode, modeLabel)
        val line = "echo ${shellQuote(first)}; echo ${shellQuote(second)}; " +
            "echo ${shellQuote(third)}"
        current.sendRaw((line + "\r").toByteArray(Charsets.UTF_8))
    }

    /**
     * 把一个字符串包成 POSIX shell 的单个参数（单引号 + 转义内部的单引号）。
     *
     * 横幅里带着**对端报上来的** `os` / `shell` / `cwd`，不转义就等于把
     * 远端可控的字符串直接拼进命令行——那是命令注入。
     */
    private fun shellQuote(text: String): String {
        val sb = StringBuilder(text.length + 2)
        sb.append('\'')
        for (ch in text) {
            if (ch == '\'') sb.append("'\\''") else sb.append(ch)
        }
        sb.append('\'')
        return sb.toString()
    }

    /**
     * 往终端追加一行**系统消息**（我们自己说的话）。
     *
     * 活着的 PTY 会话里**绝不能进终端**：那块屏幕是远端 shell 的，我们插进去
     * 的字会压在它自己的输出上（实测踩过：切换身份的横幅叠在新提示符上）。
     * 这时候改用状态栏（当下的情况）+ toast（引人注意），一个字都不进屏幕。
     *
     * 判断用「已握手 + shell 模式」：连接过程中的失败消息走不到这条，
     * 会正常写进终端留档（那时屏幕上还没有远端程序在跑）。
     */
    private fun appendSystem(text: String) {
        if (link?.connected == true && grantedMode == MODE_SHELL) {
            val trimmed = text.trim()
            setStatus(trimmed)
            toast(trimmed)
            return
        }
        append(text)
    }

    private fun append(text: String) {
        // **先清掉上一段没写完的解析状态**：远端要是停在半个转义序列中间
        // （解释器死亡、连接断开时很常见），我们自己这句话会被当成它的参数
        // 吃掉——「吞字」实测就是这么来的。
        binding.terminalView.dropPendingInput()
        // 终端视图自己解析控制序列，所以这里喂的是原始字节而不是文本。
        //
        // 把 `\n` 补成 `\r\n`：终端语义里 LF 只往下走一行、**不回列**，
        // 而 PTY 的输出会被行规程自动转成 CRLF，只有 App 自己拼的文本
        // （握手横幅、错误提示）是裸 `\n`。不补的话每一行都会往右偏移。
        val normalized = text.replace("\r\n", "\n").replace("\n", "\r\n")
        binding.terminalView.feed(normalized.toByteArray(Charsets.UTF_8))
    }

    /**
     * 终端功能键行。
     *
     * 触屏上没有 Ctrl / Esc / 方向键，但终端离不开它们。
     * CTRL 做成**粘滞键**：点一下变亮，再点某个字母就发对应的控制字符
     * （Ctrl+C = 0x03，终端会把它变成 SIGINT 打断前台程序）。
     */
    private fun setupKeyRow() {
        binding.keyEsc.setOnClickListener { sendTerminalKey(byteArrayOf(0x1B)) }
        binding.keyTab.setOnClickListener { sendTerminalKey(byteArrayOf(0x09)) }
        binding.keyUp.setOnClickListener { sendTerminalKey("\u001b[A".toByteArray()) }
        binding.keyDown.setOnClickListener { sendTerminalKey("\u001b[B".toByteArray()) }
        binding.keyLeft.setOnClickListener { sendTerminalKey("\u001b[D".toByteArray()) }
        binding.keyRight.setOnClickListener { sendTerminalKey("\u001b[C".toByteArray()) }
        binding.keyPipe.setOnClickListener { sendTerminalKey("|".toByteArray()) }
        binding.keySlash.setOnClickListener { sendTerminalKey("/".toByteArray()) }
        binding.keyDash.setOnClickListener { sendTerminalKey("-".toByteArray()) }
        binding.keyHome.setOnClickListener { sendTerminalKey("~".toByteArray()) }
        binding.keyPipeMore.setOnClickListener { sendTerminalKey(">".toByteArray()) }
        // 粘贴走 terminalView 自己的路径：远端开着括号粘贴（?2004）时
        // 会自动加上 ESC[200~ / ESC[201~ 标记。
        binding.keyPaste.setOnClickListener { binding.terminalView.pasteFromClipboard() }

        // 粘滞 CTRL 的状态放在 TerminalView 里：软键盘的字符是通过
        // InputConnection.commitText 进来的，只有那边也看得见这个状态，
        // 「点 CTRL 再按屏幕键盘的 C」才能真的发出 0x03。
        binding.terminalView.onCtrlChanged = { armed ->
            binding.keyCtrl.text =
                getString(if (armed) R.string.key_ctrl_on else R.string.key_ctrl)
        }
        binding.keyCtrl.setOnClickListener {
            binding.terminalView.ctrlArmed = !binding.terminalView.ctrlArmed
        }
        // ALT 也是粘滞键：终端里 Alt+x 就是「ESC 前缀 + x」。
        binding.terminalView.onAltChanged = { armed ->
            binding.keyAlt.text = getString(if (armed) R.string.key_alt_on else R.string.key_alt)
        }
        binding.keyAlt.setOnClickListener {
            binding.terminalView.altArmed = !binding.terminalView.altArmed
        }

        // 鼠标上报的逃生按钮。远端程序（vim / htop）崩了就不会发关闭序列，
        // 模式会一直开着——那样点屏幕只发鼠标事件，连输入法都拉不起来。
        binding.terminalView.onMouseModeChanged = { mode ->
            binding.keyMouse.text =
                getString(if (mode != 0) R.string.key_mouse_on else R.string.key_mouse)
        }
        binding.keyMouse.setOnClickListener {
            if (binding.terminalView.isMouseReporting()) {
                binding.terminalView.disableMouseReporting()
                toast(getString(R.string.mouse_off_toast))
            } else {
                // 没开的时候点一下没坏处，但要说清楚这是远端程序说了算的。
                toast(getString(R.string.mouse_off_toast))
            }
        }
    }

    /** 送一段原始字节给远端。CTRL 的粘滞处理由 TerminalView 负责。 */
    private fun sendTerminalKey(bytes: ByteArray) {
        binding.terminalView.sendBytes(bytes)
    }

    /**
     * 行式输入框要不要收起来。
     *
     * 输入法弹出来的时候屏幕竖向空间最紧张，而且用户正在往终端里打字，
     * 这排控件用不上。但有人习惯用它发整条命令，所以留了开关（默认收起）。
     */
    /**
     * 编辑设置项（token / 地址 / 超时 / 远端路径）时，**把终端让出来**。
     *
     * 为什么要这么做：实际设备上「输入法弹出 → 窗口缩小」并没有按 adjustResize
     * 生效，而是整体上推（pan）。结果就是 —— 用户正在打字的那个输入框被推出
     * 屏幕，眼前只剩一大块终端，根本看不到自己在输什么。
     *
     * 与其去赌各家的输入法行为，不如直接把内容区收起来：输入框有地方待，
     * 用户也看得见自己打的字。失焦就恢复。
     */
    /** 用户是不是正在编辑连接设置（token / 地址 / 超时 / 路径）。 */
    private var editingSettings = false

    /**
     * 进入编辑状态：把终端和键盘区都收起来，给设置腾地方。
     *
     * 连**键盘区**一起收是因为它是给终端用的功能键，编辑连接设置时一点用没有，
     * 却占着三分之一屏。收掉之后「设置区 + 标签栏 + 键盘」正好放得下，
     * 不用再跟各家输入法的 pan / resize 行为较劲。
     */
    private fun collapseForEditing() {
        if (editingSettings) return
        editingSettings = true
        binding.contentArea.visibility = View.GONE
        binding.terminalExtras.visibility = View.GONE
        // 设置区马上要显示出来（applyCompactMode 刚被输入法事件调过，
        // 那时 editingSettings 还是 false，它把设置区藏了）。
        binding.settingsPanel.visibility = View.VISIBLE
    }

    /** 收起内容区之后的恢复：由「输入法收起」和「点终端」两个时机触发。 */
    private fun endEditingSettings() {
        if (!editingSettings) return
        editingSettings = false
        binding.contentArea.visibility = View.VISIBLE
        // **键盘区要按当前页签决定**，不能无条件显示。
        //
        // 以前这里直接 `VISIBLE`：用户在文件传输页填地址、输入法一收，
        // 这排终端键（ESC/CTRL/…，约 400px）就冒出来，把传输页的输入框
        // 挤没——表现出来是「一大片空白挡住输入框」（实测报过）。
        syncTerminalExtrasVisibility()
    }

    /**
     * 终端键盘区（ESC/CTRL/ALT…）该不该显示。
     *
     * 只有**终端页**才显示它：文件传输页铺的是地址/路径/线程数那些控件，
     * 多一排终端键既没用又会把内容挤走。双栏（平板）布局里两个页面同时在，
     * 这种时候要显示。
     */
    private fun syncTerminalExtrasVisibility() {
        val dualPane = binding.tabBar.visibility != View.VISIBLE
        val show = (dualPane || showingTerminal) && !editingSettings
        binding.terminalExtras.visibility = if (show) View.VISIBLE else View.GONE
    }

    private fun hideContentWhileEditing() {
        // **只挂设置区的字段。**
        //
        // 以前这里把文件传输页的四个框（地址 / 端口 / 远端路径 / 本地目录）
        // 也算进来了，那是错的：这个机制是「收起内容区，把竖向空间全让给
        // 设置区」。可传输页的字段**本身就是内容**——收起来等于把你正在打字的
        // 那个框藏掉，屏幕上只剩一片空白（实测报过：文件传输页填 IP，输入框
        // 不可见）。传输页外面套着 ScrollView，输入法弹出时自己会滚动，
        // 不需要这层收起。
        val fields = listOf(
            binding.tokenInput,
            binding.timeoutInput,
            // 设备选择框下面那个「对端 IP」也是**设置区**的字段。
            //
            // 漏了它：点它时 editingSettings 一直是 false，输入法一弹
            // applyCompactMode 就把整个设置区藏了——用户正在打字的那个框
            // 连同设置区一起消失，屏幕上只剩一大片空白（实测报过）。
            binding.peerHostInput,
        )
        for (field in fields) {
            // **在手指按下的那一刻就收起**，而不是等拿到焦点。
            //
            // 顺序很关键：窗口上推（pan）是输入法弹出时按**当时的布局**算的。
            // 等焦点回调再收，那次计算早用旧布局算完了，推上去就成定局——
            // 设置区永远停在屏幕上方看不见。按下时收，输入法才拿着新布局算。
            field.setOnTouchListener { _, event ->
                if (event.actionMasked == android.view.MotionEvent.ACTION_DOWN) {
                    collapseForEditing()
                }
                false // 别把事件吃掉，输入框还要正常响应
            }
            field.setOnFocusChangeListener { _, hasFocus ->
                if (hasFocus) {
                    collapseForEditing()
                }
                // **失焦时不恢复。**
                //
                // 收起内容区会触发一次重排，正在编辑的字段往往当场失焦——
                // 在这里恢复的话，等于「收起 → 失焦 → 展开」，自己把自己撤销。
                // 实测日志就是这个样子：hasFocus=true 之后 100 毫秒就 false。
                //
                // 恢复交给两个明确的时机：输入法收起，或者用户点了终端。
            }
        }
    }

    private fun updateInputPanelVisibility() {
        val collapse = binding.collapseInputCheck.isChecked
        // exec 模式**不能收**：那时候终端里打字是没意义的（没有常驻 stdin），
        // 命令只能靠下方输入框发出去。收起来等于把输入途径全掐了。
        val interactive = grantedMode == MODE_SHELL
        binding.inputPanel.visibility =
            if (interactive && imeVisible && collapse) View.GONE else View.VISIBLE
    }

    /** 输入法当前是不是弹着。整个界面的收放都看这个信号。 */
    private var imeVisible = false

    /**
     * 盯住输入法的弹出/收起。
     *
     * 用「窗口可见区域被键盘挤掉多少」来判断，不需要 AndroidX 的 insets。
     */
    private fun watchIme() {
        val root = binding.root
        root.viewTreeObserver.addOnGlobalLayoutListener {
            val frame = android.graphics.Rect()
            root.getWindowVisibleDisplayFrame(frame)
            // 首次布局之前 frame.bottom 还是 0，会被算成「键盘占满全屏」，
            // 结果一启动就把设置区收起来了。必须先等它有效。
            if (frame.bottom <= 0) return@addOnGlobalLayoutListener
            val hidden = root.rootView.height - frame.bottom
            val visible = hidden > root.rootView.height * 0.15f
            if (visible != imeVisible) {
                imeVisible = visible
                applyCompactMode()
                // 键盘收了，说明用户编辑完了（或者按了返回）。
                if (!visible) endEditingSettings()
            }
        }
    }

    /**
     * 按输入法状态收放界面。
     *
     * 弹出时收起设置区、ActionBar、行式输入框，把竖向空间尽可能留给终端；
     * 收起时全部还原。**连接/断开按钮和状态栏不在收起范围内**——
     * 连接断了的时候必须还能一眼看到状态、一手按到按钮。
     */
    private fun applyCompactMode() {
        // **正在编辑设置时不能收设置区。**
        //
        // 原来是无条件收的——考虑是「在终端里打字不需要看设备/token/超时」。
        // 但用户点 token 输入框时，正在编辑的**就是**设置区里的东西：一弹键盘
        // 就把它藏了，等于把用户要打字的框从眼前拿走，屏幕上只剩一大块终端。
        //
        // 现在的分工是：
        //   编辑设置（editingSettings）→ 设置区留着，终端和键盘区收起来
        //   在终端里打字            → 设置区收起来，把空间让给终端
        binding.settingsPanel.visibility =
            if (imeVisible && !editingSettings) View.GONE else View.VISIBLE
        actionBar?.let { bar -> if (imeVisible && !editingSettings) bar.hide() else bar.show() }
        updateInputPanelVisibility()
    }

    /**
     * 设备下拉的适配器：一行画两行字（设备名 + 地址/配对状态）。
     *
     * 用自定义布局的原因：系统自带的 `simple_spinner_dropdown_item` 是按
     * **单行**设计的，第二行会被裁掉。这里给足内边距和行距。
     */
    private inner class DeviceAdapter(
        private val names: List<String>,
        private val details: List<String>,
        /** 每台设备右边显示的 IP；空串表示「不知道」，那一格就空着。 */
        private val ips: List<String>,
    ) : android.widget.BaseAdapter() {

        override fun getCount(): Int = names.size

        override fun getItem(position: Int): Any = names[position]

        override fun getItemId(position: Int): Long = position.toLong()

        override fun getView(position: Int, convertView: View?, parent: android.view.ViewGroup): View =
            bind(position, convertView, parent)

        override fun getDropDownView(
            position: Int,
            convertView: View?,
            parent: android.view.ViewGroup,
        ): View = bind(position, convertView, parent)

        private fun bind(
            position: Int,
            convertView: View?,
            parent: android.view.ViewGroup,
        ): View {
            val view = convertView
                ?: layoutInflater.inflate(R.layout.item_device, parent, false)
            view.findViewById<android.widget.TextView>(R.id.deviceName).text = names[position]
            view.findViewById<android.widget.TextView>(R.id.deviceDetail).text = details[position]
            // IP 只在**确实知道是哪台设备的**时候显示。不知道就留空——
            // 显示成别的设备的 IP 比不显示更糟（踩过那次教训）。
            val ip = ips.getOrNull(position).orEmpty()
            val ipView = view.findViewById<android.widget.TextView>(R.id.deviceIp)
            ipView.text = ip
            ipView.visibility = if (ip.isEmpty()) View.GONE else View.VISIBLE
            return view
        }
    }

    /**
     * 应用版本名。
     *
     * 从 PackageManager 读，而不是 BuildConfig：版本号的唯一来源是 cargo 的
     * Cargo.toml，构建时注入到 versionName，这里读的就是它，不会有两份。
     */
    private fun appVersion(): String = try {
        packageManager.getPackageInfo(packageName, 0).versionName ?: ""
    } catch (e: Exception) {
        ""
    }

    // =======================================================================
    // WiFi 文件传输
    //
    // 这一块**和蓝牙连接完全独立**：Rust 直接开 TCP，N 条连接 = N 个线程。
    // 所以蓝牙没连也能传文件，反过来传文件时终端照样能用。
    // =======================================================================

    // =======================================================================
    // 底部标签栏：终端 / 文件传输
    // =======================================================================

    /**
     * 切换主内容区。
     *
     * 传输功能原先藏在右上角「⋮」菜单里——传文件是常用动作，不该点两层
     * 才找得到。做成底部标签，一眼看得见、一下点得到。
     *
     * 切到文件传输时，**功能键行和行式输入面板整块隐藏**：它们是终端专属的
     * （方向键、CTRL、粘贴、发命令），摆在文件界面上只会占地方。
     */
    private fun setupTabs() {
        binding.tabTerminal.setOnClickListener { showTab(terminal = true) }
        binding.tabTransfer.setOnClickListener { showTab(terminal = false) }
        showTab(terminal = true)
    }

    private fun showTab(terminal: Boolean) {
        // 平板是双栏布局：终端和传输面板同时看得见，标签栏是隐藏的，
        // 没有「切换」这回事。照着隐藏状态直接跳过，别把终端藏没了。
        if (binding.tabBar.visibility != View.VISIBLE) return

        showingTerminal = terminal
        binding.terminalView.visibility = if (terminal) View.VISIBLE else View.GONE
        binding.transferPanel.visibility = if (terminal) View.GONE else View.VISIBLE
        // 键盘区跟着页签走——统一走这里，免得别处（比如输入法收起）又把它
        // 无条件显示出来，把文件传输页挤乱。
        syncTerminalExtrasVisibility()

        // 选中的那个标签亮起来，另一个暗下去——不然看不出现在在哪一页。
        binding.tabTerminal.isSelected = terminal
        binding.tabTransfer.isSelected = !terminal

        if (terminal) binding.terminalView.requestFocus()
    }

    // =======================================================================
    // 浏览对端文件
    //
    // 两条传输方式共用同一套渲染，只在「读目录」这一步分叉：
    // - 蓝牙连着 → 走 link，结果异步回到 onFileList
    // - 否则有 WiFi 地址 → 走 nativeWifiList，阻塞调用放后台线程
    //
    // 两边返回的都是同一段文本（第一行是路径，之后每行 D/F \t 名字 \t 大小 \t 时间），
    // 所以下面只有一套解析和一套行渲染。
    // =======================================================================

    private var browserPath = ""
    private var browserRows: android.widget.LinearLayout? = null
    private var browserTitle: android.widget.TextView? = null
    private var browserDialog: android.app.AlertDialog? = null

    private fun openBrowser(path: String) {
        val useBluetooth = pickTransport()
        if (useBluetooth == null) {
            reportTransportUnavailable()
            return
        }
        browserPath = path
        ensureBrowserDialog()
        browserRows?.removeAllViews()
        browserRows?.addView(browserLabel(getString(R.string.browse_loading)))

        if (useBluetooth) {
            // 蓝牙：请求排进引擎，读循环收到 FILE_LIST_OK 会调 onFileList。
            if (link?.requestFileList(path) != true) {
                renderBrowser("!${getString(R.string.browse_need_conn)}")
            }
        } else {
            val host = binding.wifiHostInput.text.toString().trim()
            val port = binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT
            val token = binding.tokenInput.text.toString()
            // 阻塞调用，必须离开主线程。
            Thread {
                val text = BshNative.nativeWifiList(host, port, token, path)
                ui.post { renderBrowser(text) }
            }.start()
        }
    }

    /** 蓝牙那条路的结果从这儿进来。 */
    override fun onFileList(payload: String) {
        ui.post {
            renderBrowser(payload)
            // adb 发起的请求要把结果打进日志——无头场景下没人看界面。
            if (adbListPending) {
                adbListPending = false
                if (payload.startsWith("!")) {
                    Log.i(TAG, "BSH_LIST error=${payload.removePrefix("!")}")
                } else {
                    Log.i(TAG, "BSH_LIST\n$payload")
                }
            }
        }
    }

    private fun browserLabel(text: String): android.widget.TextView =
        android.widget.TextView(this).apply {
            this.text = text
            setPadding(24, 16, 24, 16)
            textSize = 14f
        }

    private fun ensureBrowserDialog() {
        if (browserDialog != null) return
        val root = android.widget.LinearLayout(this).apply {
            orientation = android.widget.LinearLayout.VERTICAL
            setPadding(24, 8, 24, 8)
        }
        browserTitle = android.widget.TextView(this).apply {
            textSize = 13f
            setPadding(24, 8, 24, 8)
            setTextIsSelectable(true)
        }
        root.addView(browserTitle)

        val bar = android.widget.LinearLayout(this).apply {
            orientation = android.widget.LinearLayout.HORIZONTAL
        }
        bar.addView(browserBarButton(R.string.browse_up) { openBrowser(parentOf(browserPath)) })
        bar.addView(browserBarButton(R.string.browse_refresh) { openBrowser(browserPath) })
        root.addView(bar)

        val scroll = android.widget.ScrollView(this)
        val rows = android.widget.LinearLayout(this).apply {
            orientation = android.widget.LinearLayout.VERTICAL
        }
        scroll.addView(rows)
        // 给个高度上限，不然目录一长就把对话框撑出屏幕。
        root.addView(scroll, android.widget.LinearLayout.LayoutParams(
            android.widget.LinearLayout.LayoutParams.MATCH_PARENT,
            0, 1f,
        ))
        browserRows = rows

        browserDialog = android.app.AlertDialog.Builder(this)
            .setTitle(R.string.browse_title)
            .setView(root)
            .setPositiveButton(R.string.browse_close, null)
            .create()
        browserDialog?.setOnDismissListener { browserDialog = null }
        // 建完必须 show()——只 create() 是什么都不会出现的（踩过）。
        browserDialog?.show()
    }

    private fun browserBarButton(labelRes: Int, onClick: () -> Unit): android.widget.Button =
        android.widget.Button(this).apply {
            setText(labelRes)
            textSize = 13f
            minWidth = 0
            setOnClickListener { onClick() }
        }

    /** 取上一级目录；已经在根上就返回根。 */
    private fun parentOf(path: String): String {
        val p = path.trimEnd('/')
        val idx = p.lastIndexOf('/')
        return when {
            idx > 0 -> p.substring(0, idx)
            idx == 0 -> "/"
            else -> p
        }
    }

    private fun renderBrowser(payload: String) {
        ensureBrowserDialog()
        browserRows?.removeAllViews()
        if (payload.startsWith("!")) {
            browserTitle?.text = payload.removePrefix("!")
            browserRows?.addView(browserLabel(getString(R.string.browse_empty)))
            return
        }
        val lines = payload.split('\n')
        val path = lines.firstOrNull().orEmpty()
        if (path.isNotEmpty()) browserPath = path
        browserTitle?.text = path

        var dirs = 0
        var files = 0
        for (line in lines.drop(1)) {
            if (line.isBlank()) continue
            val parts = line.split('\t')
            if (parts.size < 2) continue
            val isDir = parts[0] == "D"
            val name = parts[1]
            val size = parts.getOrNull(2)?.toLongOrNull() ?: 0L
            val mtime = parts.getOrNull(3)?.toLongOrNull() ?: 0L
            if (isDir) dirs++ else files++

            val row = android.widget.TextView(this).apply {
                textSize = 15f
                setPadding(24, 20, 24, 20)
                text = if (isDir) "📁  $name" else "📄  $name        ${humanSize(size)}"
                setOnLongClickListener {
                    showEntryMenu(path, name, isDir, size, mtime)
                    true
                }
                setOnClickListener {
                    // 「选目录」模式下点目录 = 选定它，而不是进去。
                    if (isDir && browserPickMode != null) {
                        confirmPick(path, name)
                        return@setOnClickListener
                    }
                    if (isDir) {
                        openBrowser(if (path.endsWith("/")) "$path$name" else "$path/$name")
                    } else {
                        // 点文件 = 把它填进「取回」的路径，关掉浏览器就能下载。
                        // 不直接开始下载：用户可能还想看看别的、或者改个本地文件名。
                        binding.remotePathInput.setText(
                            if (path.endsWith("/")) "$path$name" else "$path/$name"
                        )
                        remotePathAuto = false
                        browserDialog?.dismiss()
                        toast(getString(R.string.browse_pick))
                    }
                }
            }
            browserRows?.addView(row)
        }
        if (dirs == 0 && files == 0) {
            browserRows?.addView(browserLabel(getString(R.string.browse_empty)))
        } else {
            browserRows?.addView(browserLabel(getString(R.string.browse_dir_rows, dirs, files)))
        }
    }

    // =======================================================================
    // 传输方式：自动 / 蓝牙 / WiFi
    //
    // 原先是我按「填了 WiFi 地址就走 WiFi」自动挑的——那是猜。用户可能就想
    // 走蓝牙（对端没连同一个网），也可能明明连着蓝牙却要用 WiFi 传大文件。
    // 给个明确的选项，别再猜。
    // =======================================================================

    private val transports = listOf(
        0 to R.string.transport_auto,
        1 to R.string.transport_bt,
        2 to R.string.transport_wifi,
    )

    /** 用户选的传输方式：0 自动、1 只蓝牙、2 只 WiFi。 */
    private fun transportChoice(): Int =
        transports.getOrNull(binding.transportSpinner.selectedItemPosition)?.first ?: 0

    /** 有没有可用的 WiFi 目标（地址填了才算）。 */
    private fun hasWifiTarget(): Boolean =
        binding.wifiHostInput.text.toString().trim().isNotEmpty()

    /** WiFi 地址和端口（端口没填就用默认的）。**文件传输用这个。** */
    private fun wifiTarget(): Pair<String, Int> = Pair(
        binding.wifiHostInput.text.toString().trim(),
        binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT,
    )

    /**
     * **终端**的对端地址。
     *
     * 优先用设备框下面那个 IP（用户显式填了就是要连它），空着才退回
     * 文件传输那边的值——绝大多数时候两者是同一台机器，但**允许不一样**
     * （终端连一台、传文件传另一台）。
     *
     * 端口固定用**终端通道**的端口，不是文件传输那个。
     */
    private fun terminalTarget(): Pair<String, Int> {
        val own = binding.peerHostInput.text.toString().trim()
        val host = own.ifEmpty { binding.wifiHostInput.text.toString().trim() }
        return Pair(host, wifiTerminalPort)
    }

    /**
     * 按「传输方式」下拉框挑一条链路给**终端会话**用。
     *
     * 和文件传输共用同一个开关——它表达的就是「怎么和对端说话」，两条路
     * 不该有各说各话的选择。但**地址**各用各的：终端用 [terminalTarget]。
     *
     * 返回 `null` 表示用户选的那条当前不可用（调用方提示，**不偷偷换成另一条**）。
     */
    private fun chooseTransport(device: BluetoothDevice): ShellTransport? {
        val bt = BluetoothTransport(device, ShellLink.DEFAULT_UUID)
        val (host, port) = terminalTarget()
        return when (transportChoice()) {
            1 -> bt
            2 -> if (host.isNotEmpty()) TcpTransport(host, port) else null
            else -> {
                // 自动：有地址就**先试 WiFi**，连不上再退蓝牙。
                //
                // WiFi 快得多（交互式终端不再有回显延迟），但执行端的 WiFi
                // 通道可能没开、地址也可能过期。退到蓝牙总比连不上强，
                // 而且状态栏显示的是**真正连上的那条**。
                if (host.isEmpty()) bt else FallbackTransport(TcpTransport(host, port), bt)
            }
        }
    }

    private fun btReady(): Boolean = link?.connected == true

    /**
     * 按用户的选择决定走哪条路。
     *
     * 返回 `true` = 蓝牙，`false` = WiFi，`null` = 用户选的那条当前不可用
     * （调用方负责提示，不能默默换成另一条——那正是「猜」）。
     */
    private fun pickTransport(): Boolean? = when (transportChoice()) {
        1 -> if (btReady()) true else null
        2 -> if (hasWifiTarget()) false else null
        else -> when {
            hasWifiTarget() -> false
            btReady() -> true
            else -> null
        }
    }

    /**
     * 装身份下拉框。
     *
     * **必须在 `restoreSettings()` 之前调**：那里要 `setSelection` 恢复上次的选择，
     * 没有适配器时是空操作——用户会看到选择被重置成「普通」，而且连上去的身份
     * 也不是他上次选的那个。
     */
    private fun setupElevateSpinner() {
        binding.elevateSpinner.adapter = ArrayAdapter(
            this,
            android.R.layout.simple_spinner_item,
            elevates.map { getString(it.second) },
        ).apply { setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item) }
        binding.elevateSpinner.onItemSelectedListener =
            object : android.widget.AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: android.widget.AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long,
                ) {
                    saveSettings()
                    val wanted = elevateChoice()
                    // **只在真的换了身份时才下发。**
                    //
                    // Spinner 在**打开下拉框**时也会对当前项回调一次：不判断的话，
                    // 用户只是点开看一眼有哪些选项，服务端就把常驻解释器重启了
                    // —— 他 shell 里的 cd、变量全没了。实测踩到过。
                    if (wanted == lastSentElevate) return
                    // 先记下来再判 link：没连接时用户改的选择要算"已记下"，
                    // 否则连上之后会被当成一次新变化、多下发一遍（服务端那次
                    // 会因为"身份没变"而跳过重启，但没必要发）。
                    lastSentElevate = wanted
                    val l = link ?: return
                    Log.i(TAG, "BSH_ELEVATE request=$wanted")
                    l.setElevate(wanted)
                }

                override fun onNothingSelected(parent: android.widget.AdapterView<*>?) = Unit
            }
    }

    private fun setupTransportSpinner() {
        val labels = transports.map { getString(it.second) }
        binding.transportSpinner.adapter = ArrayAdapter(
            this,
            android.R.layout.simple_spinner_item,
            labels,
        ).apply { setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item) }
        binding.transportSpinner.onItemSelectedListener =
            object : android.widget.AdapterView.OnItemSelectedListener {
                override fun onItemSelected(
                    parent: android.widget.AdapterView<*>?,
                    view: View?,
                    position: Int,
                    id: Long,
                ) {
                    saveTransferSettings()
                    updateTargetInfo()
                }

                override fun onNothingSelected(parent: android.widget.AdapterView<*>?) = Unit
            }
    }

    /** 传输方式当前不可用时给一句具体的提示，而不是笼统地失败。 */
    private fun reportTransportUnavailable() {
        toast(
            getString(
                if (transportChoice() == 1) R.string.transport_need_bt
                else R.string.transport_need_wifi
            )
        )
    }

    // -----------------------------------------------------------------------
    // 蓝牙下载
    //
    // 和上传相反的方向：请求排进引擎，对端一块块发回来，数据以事件形式
    // 到达（读循环线程上），所以写文件在那边做、刷界面才 post 回主线程。
    // -----------------------------------------------------------------------

    private var btDownloadOut: java.io.FileOutputStream? = null
    private var btDownloadBytes = 0L
    private var btDownloadTotal = 0L
    private var btDownloadPath = ""

    private fun startBluetoothDownload() {
        val remote = binding.remotePathInput.text.toString().trim()
        if (remote.isEmpty()) {
            toast(getString(R.string.need_remote_path))
            return
        }
        val name = remote.substringAfterLast('/').ifEmpty { "download.bin" }
        btDownloadPath = downloadTarget(name)
        btDownloadBytes = 0
        btDownloadTotal = 0
        btDownloadOut = try {
            java.io.FileOutputStream(btDownloadPath)
        } catch (e: Exception) {
            toast("写不了 $btDownloadPath：${e.message}")
            return
        }
        lastTransferTarget = btDownloadPath
        // **必须在发 FileGet 之前**标记成「下载中」：
        // 服务端回的 FileOk 里带着文件总大小，而 onFileOk 正是靠 active
        // 判断这条回复属不属于当前下载。晚一步标记，它就会被当成无关回复
        // 丢掉，界面上永远显示 `?`、也算不出预估时间。
        beginTransfer(Active.BT_DOWN)
        if (link?.requestFileGet(remote) != true) {
            finishBluetoothDownload(getString(R.string.transfer_link_lost))
        }
    }

    override fun onFileData(bytes: ByteArray) {
        // 这个回调在读循环线程上——写文件就地做（快），刷界面才回主线程。
        val out = btDownloadOut ?: return
        // 取消之后对端可能还在发，把收到的块直接丢掉——
        // 连接要留着（还要继续用它做别的），只是不再写盘。
        if (btCancelled) return
        try {
            out.write(bytes)
        } catch (e: Exception) {
            ui.post { finishBluetoothDownload("写文件失败：${e.message}") }
            return
        }
        btDownloadBytes += bytes.size
        val done = btDownloadBytes
        ui.post {
            // 不知道总大小时就只显示已收字节数，不画进度条（画不了比例）。
            if (!shouldRefreshDisplay()) return@post
            val suffix = rateEtaSuffix(done, btDownloadTotal)
            binding.transferText.text = getString(
                R.string.transfer_progress_bt,
                humanSize(done),
                if (btDownloadTotal > 0) humanSize(btDownloadTotal) else "?",
                if (btDownloadTotal > 0) ((done * 100 / btDownloadTotal).toInt()) else 0,
            ) + if (suffix.isEmpty()) "" else " · $suffix"
        }
    }

    override fun onFileEnd() {
        ui.post { finishBluetoothDownload(null) }
    }

    private fun finishBluetoothDownload(error: String?) {
        endTransfer()
        runCatching { btDownloadOut?.flush() }
        runCatching { btDownloadOut?.close() }
        btDownloadOut = null
        binding.transferText.text = error
            ?: getString(R.string.transfer_done_dl, humanSize(btDownloadBytes), btDownloadPath)
    }

    /** 服务端确认了身份切换：报出新的身份和它真正用的解释器。 */
    override fun onElevateOk(elevate: Int, shell: String) {
        ui.post {
            // 用**短名**：下拉框标签是「执行身份：普通（应用自身权限）」这种，
            // 塞进状态栏会变成「已切换执行身份：执行身份：普通（应用自身权限）…」。
            val name = elevateShortName(elevate)
            // 说清楚**现在真正在用什么**：服务端重启解释器之后回报的那个才是准的。
            setStatus(getString(R.string.elevate_switched, name, shell))
            // 活的 PTY 里交给 appendSystem：那块屏幕是远端的，写进去会压在
            // 新解释器的提示符上（实测重叠，截图为证）；exec 模式才进终端。
            appendSystem(getString(R.string.elevate_switched, name, shell))
            updateTargetInfo()
        }
    }

    /**
     * 远端解释器退出了（用户敲了 `exit`）——**连接是好的，但管道里没人接命令**。
     *
     * 此时必须断开并自动重连：不重连的话用户对着死屏幕打字，命令发过去
     * 没人接（实测症状：敲完 exit 就再也输不进任何东西，只能手动重连）。
     *
     * 重连**沿用刚才会话的走法**（TCP 还是蓝牙）：`lastConnectManualIp`。
     * 不沿用的话，下拉框可能已经被同步到设备那行，connect() 会判回蓝牙——
     * 用户连的明明是 IP。
     *
     * 有个小延时：等旧会话在服务端把 su/pty 清理完，别和新连接抢资源。
     *
     * **连上就死不算「用户敲了 exit」**：那种情况（比如 root 身份但 su 被拒）
     * 每次重连都会立刻再死一次，自动重连就成了死循环。连续几次都是秒退就
     * 停下来交给用户判断，见 [rapidExitCount]。
     */
    private fun onRemoteShellExited() {
        if (autoReconnecting) return
        if (grantedMode != MODE_SHELL) return
        val current = link ?: return

        // 这条连接活了多久？活得够久说明刚才那次退出是正常的 `exit`。
        val aliveMs = android.os.SystemClock.elapsedRealtime() - connectedAtMs
        rapidExitCount = if (aliveMs < RAPID_EXIT_WINDOW_MS) rapidExitCount + 1 else 0
        if (rapidExitCount > MAX_RAPID_EXITS) {
            Log.i(TAG, "BSH_EXIT gave up after $rapidExitCount rapid exits")
            val giveUp = getString(R.string.remote_exit_give_up, rapidExitCount)
            setStatus(giveUp)
            append(giveUp + "\n")
            current.close()
            return
        }

        autoReconnecting = true
        Log.i(
            TAG,
            "BSH_EXIT remote shell exited after ${aliveMs}ms, reconnecting " +
                "(manualIp=$lastConnectManualIp, rapid=$rapidExitCount)",
        )
        // 远端 shell 已经死了，屏幕上不会再有输出——这行写在终端里不会重叠。
        // 必须带换行：不带的话新解释器的提示符会接在同一行上（实测过）。
        setStatus(getString(R.string.remote_exit_reconnect))
        append(getString(R.string.remote_exit_reconnect) + "\n")
        current.close()
        binding.root.postDelayed({
            if (lastConnectManualIp) {
                connectToManualIp(clearOutput = false)
            } else {
                connect(clearOutput = false)
            }
            autoReconnecting = false
            // 状态栏交给 connect 那条路自己写（「正在连接…」→「已连接…」，
            // 失败就是失败原因）。这里再写一句「已自动重连」会在**重连失败**
            // 时撒谎，而且马上就会被覆盖，没有意义。
        }, RECONNECT_DELAY_MS)
    }

    override fun onNetInfo(text: String) {
        // 格式（字段次序固定，按位置取）：
        //   `文件端口 \t 终端端口 \t 设备名 \t 蓝牙地址 \t 地址...`
        //
        // 两个端口分开报，因为执行端把它们放在**两个监听器**上。
        // 设备名和蓝牙地址是执行端**自己的身份**——用 IP 直连时客户端本来
        // 不知道对面是哪台机器，靠这两个字段把设备行显示成真实设备。
        // 老服务端不报后两个，取出来是 null，按空串处理。
        val parts = text.split('\t')
        val port = parts.getOrNull(0)?.toIntOrNull() ?: 0
        val terminalPort = parts.getOrNull(1)?.toIntOrNull() ?: 0
        val name = parts.getOrNull(2).orEmpty()
        val btAddress = parts.getOrNull(3).orEmpty()
        val addrs = parts.drop(4).filter { it.isNotBlank() }
        peerReportedName = name
        peerReportedAddress = btAddress
        ui.post {
            applyNetInfo(addrs, port, terminalPort)
            // **身份可能到得比握手晚**：NetInfo 是握手之后才发的，而
            // onHandshake 先执行——那时候这两个值还是空，设备行已经用
            // 兜底的地址画完了。这里补上，再把下拉框重新对一次。
            if (link?.connected == true) {
                connectedDeviceName = sequenceOf(
                    peerReportedName,
                    link?.peerName().orEmpty(),
                ).firstOrNull { it.isNotBlank() } ?: link?.peerAddress()
                connectedDeviceAddr = sequenceOf(
                    peerReportedAddress,
                    link?.peerAddress().orEmpty(),
                ).firstOrNull { it.isNotBlank() }
                syncSpinnerToConnected()
                updateTargetInfo()
            }
        }
    }

    /**
     * 用对端报来的地址自动填好 WiFi 文件传输。
     *
     * **只在用户没自己填过的时候填**：他要是手动写了地址，那是他的选择，
     * 不能被对端报来的值覆盖掉。
     */
    private fun applyNetInfo(addrs: List<String>, port: Int, terminalPort: Int) {
        // 终端端口单独存：文件传输那个端口不该被终端占用，反之亦然。
        if (terminalPort > 0) {
            wifiTerminalPort = terminalPort
        }
        if (addrs.isEmpty() || (port <= 0 && terminalPort <= 0)) {
            // 对端没开任何一条 WiFi 通道，或者算不出自己的地址——什么都不做，
            // 更不能把已有的值清掉。
            //
            // **判的是「两条都关」**：只开终端通道、不开文件传输是完全正常的
            // 用法，那时候地址照样要填进来（终端就靠它连）。
            return
        }
        if (wifiHostAuto) {
            suppressNetWatch = true
            try {
                binding.wifiHostInput.setText(addrs.first())
                // 设置区那个 IP 框是给终端用的同一个值，也要跟上。
                binding.peerHostInput.setText(addrs.first())
            } finally {
                suppressNetWatch = false
            }
            lastNetAddrs = addrs
        }
        if (wifiPortAuto && port > 0) {
            suppressNetWatch = true
            try {
                binding.wifiPortInput.setText(port.toString())
            } finally {
                suppressNetWatch = false
            }
        }
        saveTransferSettings()
    }

    /** 用户自己改过 WiFi 地址没有；没改过就可以被对端报来的值覆盖。 */
    private var wifiHostAuto = true
    /**
     * 终端那个 IP 框用户改过没有。
     *
     * 没改过时会被「当前连上的设备报来的地址」覆盖；改过就一直是用户的。
     */
    private var peerHostAuto = true
    private var wifiPortAuto = true
    private var lastNetAddrs: List<String> = emptyList()

    private fun setupTransfer() {
        // SeekBar 是 0..63，加 1 就是用户看到的 1..64。
        binding.threadsBar.setOnSeekBarChangeListener(
            object : android.widget.SeekBar.OnSeekBarChangeListener {
                override fun onProgressChanged(
                    seekBar: android.widget.SeekBar?,
                    progress: Int,
                    fromUser: Boolean,
                ) {
                    // 拖滑块 → 同步到输入框
                    setThreadsText(progress + 1)
                    if (fromUser) saveTransferSettings()
                }

                override fun onStartTrackingTouch(seekBar: android.widget.SeekBar?) = Unit
                override fun onStopTrackingTouch(seekBar: android.widget.SeekBar?) = Unit
            }
        )

        // 输入框 → 同步到滑块。
        //
        // 两边要能互相驱动，所以用一个 flag 挡住回环：滑块改了去设文本、
        // 文本变了又去设滑块，不加闸就会无限来回。
        binding.threadsText.addTextChangedListener(
            object : android.text.TextWatcher {
                override fun afterTextChanged(s: android.text.Editable?) {
                    if (syncingThreads) return
                    val n = s?.toString()?.toIntOrNull() ?: return
                    if (n < 1 || n > 64) return // 输到一半（比如刚敲了个 6）先不管
                    syncingThreads = true
                    try {
                        binding.threadsBar.progress = n - 1
                    } finally {
                        syncingThreads = false
                    }
                    saveTransferSettings()
                }

                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
            }
        )
        // 失焦时把越界的输入收回来：用户可能敲了 0 或者 99 就不管了。
        binding.threadsText.setOnFocusChangeListener { _, hasFocus ->
            if (!hasFocus) normalizeThreads()
        }

        setupTransportSpinner()
        binding.cancelTransferButton.setOnClickListener { cancelActiveTransfer() }
        updateTargetInfo()
        binding.sendFileButton.setOnClickListener { pickFile() }
        binding.getFileButton.setOnClickListener { startTransfer(upload = false) }
        binding.browseButton.setOnClickListener { openBrowser("") }
        // 存储权限按钮已挪进右上角菜单（见 showSettingsMenu）。

        // 身份下拉框的适配器在 setupElevateSpinner() 里装（早于 restoreSettings，
        // 否则 setSelection 是空操作、选择会被吞掉）。

        // 用户一旦手动碰过远端名字，就固定住它，换文件时不再自动改。
        binding.remotePathInput.addTextChangedListener(
            object : android.text.TextWatcher {
                override fun afterTextChanged(s: android.text.Editable?) {
                    if (!suppressRemoteWatch) remotePathAuto = false
                }

                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
            }
        )

        // WiFi 地址/端口同理：用户改过就不能被对端报来的值覆盖。
        binding.wifiHostInput.addTextChangedListener(simpleWatcher { wifiHostAuto = false })
        binding.wifiPortInput.addTextChangedListener(simpleWatcher { wifiPortAuto = false })
        // 设置区里那个 IP 框（设备选择框下面）：**终端的**对端地址。
        //
        // 和「文件传输」页那个**故意不联动**：两者可以指向不同的机器
        // （终端连一台、传文件传另一台，就这么用）。终端这个默认取当前
        // 连上的设备报来的地址，用户改过就以用户的为准。
        binding.peerHostInput.addTextChangedListener(simpleWatcher { peerHostAuto = false })
    }

    /** 只关心「用户改过没有」的监听器。 */
    private fun simpleWatcher(onUserEdit: () -> Unit) = object : android.text.TextWatcher {
        override fun afterTextChanged(s: android.text.Editable?) {
            if (!suppressNetWatch) onUserEdit()
        }

        override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
        override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) = Unit
    }

    /** 程序自己填地址时不要误判成「用户改的」。 */
    private var suppressNetWatch = false

    /** 这个远端名字是不是「系统自动填的」（用户没改过）。 */
    private var remotePathAuto = true

    /** 执行身份选项（序号 → 字符串资源）。索引和协议里的 `Elevate` 取值一致。 */
    private val elevates = listOf(
        0 to R.string.elevate_none,
        1 to R.string.elevate_root,
        2 to R.string.elevate_shizuku,
    )

    /**
     * 已经下发给服务端的身份。
     *
     * 用来判断「用户是不是真的换了」——Spinner 打开下拉框时会对当前项回调一次，
     * 不比较的话点开看一眼就会白白重启一次解释器。
     */
    private var lastSentElevate = -1

    /**
     * WiFi **终端**通道的端口。
     *
     * 和执行端的文件传输端口**分开**（默认 8899 / 8900）：传大文件时几十条
     * 连接挤在文件通道上排队，终端挤在一起敲一个字符要等半天。
     *
     * 对端会在握手时报过来（`NetInfo`），本地也存一份，没连过蓝牙时能用。
     */
    private var wifiTerminalPort = DEFAULT_WIFI_TERMINAL_PORT

    /** 执行身份的**短名**，给状态栏和终端里那行提示用。 */
    private fun elevateShortName(elevate: Int): String = getString(
        when (elevate) {
            1 -> R.string.elevate_short_root
            2 -> R.string.elevate_short_shizuku
            else -> R.string.elevate_short_none
        }
    )

    /** 当前选中的执行身份。 */
    private fun elevateChoice(): Int =
        elevates.getOrNull(binding.elevateSpinner.selectedItemPosition)?.first ?: 0

    /** 最近一次握手的完整信息，给「会话信息」对话框用。 */
    private var lastSessionInfo = ""

    /**
     * 刷新「目标设备」那一行。
     *
     * 文件传输面板里全是路径和按钮，看不出这些操作会落到**哪台设备**上。
     * 传错设备的代价很高（几百 MB 传错地方），所以把目标摆在最上面，
     * 而且把实际会用的通道也写出来——用户选了「自动」的话，他自己也未必
     * 清楚最后走的是哪条。
     */
    private fun updateTargetInfo() {
        // **只相信实际连上的那台。**
        // 之前这里是「连着就用名字、没连就用下拉框里选中的那台」，
        // 结果界面显示的可以是完全另一台设备（实测显示成平板、实际连的是
        // 小米13）——传错设备的代价很高，所以宁可不显示，也不能显示错的。
        val connected = link?.connected == true
        val name = connectedDeviceName
        val addr = connectedDeviceAddr

        binding.targetInfoText.text = when {
            !connected -> getString(R.string.target_unknown)
            name == null && addr == null -> getString(R.string.target_unknown)
            else -> {
                val who = name?.takeIf { it.isNotBlank() } ?: getString(R.string.target_this_link)
                // 蓝牙地址照旧显示——它是设备的稳定标识，比 IP 靠谱。
                val where_ = addr?.takeIf { it.isNotBlank() }?.let { " $it" }.orEmpty()
                // 实际链路（`tcp 192.168.10.7:8900`）单独说。IP 属于这里，
                // 不该拿去当设备名。
                val link = link?.linkLabel()?.takeIf { it.isNotBlank() }?.let { " · $it" }.orEmpty()
                when (pickTransport()) {
                    // 选了蓝牙但没连上，或者选了 WiFi 但地址没填——
                    // 说明这次操作会失败，直接讲清楚。
                    null -> getString(R.string.target_unavailable)
                    true -> getString(R.string.target_bt, who, where_) + link
                    false -> getString(
                        R.string.target_wifi,
                        who,
                        binding.wifiHostInput.text.toString().trim(),
                        wifiTerminalPort,
                    ) + link
                }
            }
        }
    }



    /**
     * 把下拉框选到「实际连上的那台」。
     *
     * 按地址直连（adb、或者上次记住的设备）时，下拉框可能还停在别的设备上，
     * 那样下次点「连接」就会连错。
     */
    private fun syncSpinnerToConnected() {
        val addr = connectedDeviceAddr ?: return
        if (addr.isBlank()) return
        if (binding.deviceSpinner.adapter == null) return
        val ip = link?.linkHost().orEmpty()

        // **按地址在已画出来的那三列里找**，不能拿 adapter.getItem() 找：
        // 它返回的是**设备名**，里面根本没有地址——以前就是这么写的，于是
        // 永远找不到，每次连接都往头上多插一条，列表里同一台设备出现两次。
        val at = lastDetails.indexOfFirst { it.contains(addr, ignoreCase = true) }
        if (at >= 0) {
            // 设备本来就在列表里：**只把右边那个 IP 补上**，不再插一条。
            val details = lastDetails.toMutableList()
            val ips = lastIps.toMutableList()
            details[at] = "$addr   ${getString(R.string.paired_tag)}"
            ips[at] = ip
            binding.deviceSpinner.adapter = DeviceAdapter(lastNames, details, ips)
            // 列表重建后选择项可能变了，IP 框显隐重算一次。
            updatePeerHostVisibility()
            lastDetails = details
            lastIps = ips
            if (binding.deviceSpinner.selectedItemPosition != at) {
                Log.i(TAG, "BSH_CONNECT spinner synced to index $at ($addr)")
                binding.deviceSpinner.setSelection(at)
            }
            return
        }

        // 列表里确实没有（比如设备没配对、或者按地址直连的）：插一条进去，
        // 这样下拉框显示的和实际连的仍然一致。
        // 用**同一个** DeviceAdapter 画，才能保持「名字 / 蓝牙地址 / 右边 IP」
        // 那三列样式。以前这里换成系统的 ArrayAdapter，整行会退化成单行。
        val names = mutableListOf(connectedDeviceName?.takeIf { it.isNotBlank() } ?: addr)
        val details = mutableListOf("$addr   ${getString(R.string.paired_tag)}")
        val ips = mutableListOf(ip)
        names += lastNames
        details += lastDetails
        ips += lastIps
        binding.deviceSpinner.adapter = DeviceAdapter(names, details, ips)
        // 列表重建后选择项可能变了，IP 框显隐重算一次。
        updatePeerHostVisibility()
        binding.deviceSpinner.setSelection(0)
        Log.i(TAG, "BSH_CONNECT spinner added ${names[0]} / ${details[0]} / ip=${ips[0]}")
    }

    /** 实际连上的那台设备的名字 / 地址（断开时清空）。 */
    /** 最近一次画出来的三列（名字 / 详情 / IP），插「已连接」那条时复用。 */
    private var lastNames: List<String> = emptyList()
    private var lastDetails: List<String> = emptyList()
    private var lastIps: List<String> = emptyList()

    /**
     * 对端**报上来的**自己的蓝牙名和地址。
     *
     * 用 IP 直连时客户端本来不知道对面是哪台机器；这两个值由执行端在
     * `NetInfo` 里回报。设备行优先用它们。
     */
    private var peerReportedName: String = ""
    private var peerReportedAddress: String = ""

    private var connectedDeviceName: String? = null
    private var connectedDeviceAddr: String? = null

    // -----------------------------------------------------------------------
    // 速度与预估时间
    //
    // 在**界面这一层**算而不是在 Rust 里：进度本来就是 300ms 轮询一次拿到的，
    // 在这里顺带差分最省事，而且蓝牙上传、蓝牙下载、WiFi 传输三条路
    // 全都走同一套代码。
    // -----------------------------------------------------------------------

    /** 最近几秒的 (时间, 已完成字节数) 采样。 */
    private val rateSamples = ArrayDeque<Pair<Long, Long>>()
    /** 平滑后的速率（字节/秒）。 */
    private var rateBps = 0.0
    /** 平滑后的剩余秒数，-1 = 还没算出来。 */
    private var etaSecs = -1L

    /** 上次刷新进度文字的时间。 */
    private var lastDisplayAt = 0L

    /** 每次开始新传输都要重置，否则会把上一次的速率带过来。 */
    private fun resetRate() {
        rateSamples.clear()
        rateBps = 0.0
        etaSecs = -1L
        lastDisplayAt = 0L
    }

    /**
     * 进度文字一秒刷一次就够了。
     *
     * **采样要密、显示要疏**：窗口里的样本越多算得越准（蓝牙上传的轮询是
     * 每 4 毫秒一次），但屏幕上的数字每 4 毫秒变一次，人眼看到的就是「抖」
     * ——哪怕底层已经完全平滑了。分开之后，数字稳定地一秒一跳，读起来清楚。
     */
    private fun shouldRefreshDisplay(): Boolean {
        val now = System.currentTimeMillis()
        if (now - lastDisplayAt < 1000) return false
        lastDisplayAt = now
        return true
    }

    /**
     * 喂一个进度样本，返回平滑后的速率（字节/秒）。
     *
     * **用整个窗口而不是相邻两次采样**：速率是 `Δ字节 / Δ时间`，而 Δ 越小
     * 抖动越大——相邻两次采样的结果会被单次调度的迟早放大成几倍的跳变，
     * 显示出来就是数字乱闪、预估时间来回蹦。
     * 拿最近几秒的总量去除以总时间，同样的抖动会被摊薄掉。
     */
    private fun feedRate(done: Long): Double {
        val now = System.currentTimeMillis()
        rateSamples.addLast(now to done)
        while (rateSamples.size > 2 && now - rateSamples.first().first > RATE_WINDOW_MS) {
            rateSamples.removeFirst()
        }
        if (rateSamples.size < 2) return 0.0
        val (t0, b0) = rateSamples.first()
        val dt = (now - t0) / 1000.0
        // 窗口还没拉开时算出来的值没意义。
        if (dt < 0.5) return rateBps
        val windowed = (done - b0) / dt
        // 窗口本身已经稳了，这里再套一层轻度平滑，压掉最后一点台阶。
        // 新样本只占两成：窗口已经摊平了突发，这里再把残余抖动压掉。
        rateBps = if (rateBps <= 0.0) windowed else rateBps * 0.8 + windowed * 0.2
        if (rateBps < 0) rateBps = 0.0
        return rateBps
    }

    /**
     * 拼出「8.5 MB/s · 剩 3 秒」这一截。
     *
     * 速率还没测出来、或者已经传完时返回空串——那时候显示「剩 --」
     * 只会让人以为卡住了。
     */
    private fun rateEtaSuffix(done: Long, total: Long): String {
        // 在这里喂样本，调用处就只管传「已完成字节数」——之前把速率本身
        // 传进来过，类型对不上才发现（这两个参数都是数字，很容易看走眼）。
        feedRate(done)
        if (rateBps <= 0.0) return ""
        val rate = getString(R.string.rate, humanSize(rateBps.toLong()))
        if (total <= 0 || done >= total) {
            etaSecs = -1
            return rate
        }
        val raw = ((total - done) / rateBps).toLong()
        // 预估时间也平滑。速率即使稳住了，剩余字节数也一直在变，
        // 直接显示原始值会一秒一跳。
        etaSecs = if (etaSecs < 0) raw else (etaSecs * 0.8 + raw * 0.2).toLong()
        return "$rate · " + getString(R.string.eta, humanDuration(etaSecs))
    }

    /** 把秒数说成人话：90 → 「1 分 30 秒」。 */
    private fun humanDuration(secs: Long): String = when {
        secs < 60 -> "${secs}秒"
        secs < 3600 -> "${secs / 60}分${secs % 60}秒"
        else -> "${secs / 3600}时${(secs % 3600) / 60}分"
    }

    /** 程序自己改远端名字时不要把它误判成「用户改的」。 */
    private var suppressRemoteWatch = false

    /** 由程序设置远端名字（不算用户编辑）。 */
    private fun setRemotePathAuto(name: String) {
        suppressRemoteWatch = true
        try {
            binding.remotePathInput.setText(name)
        } finally {
            suppressRemoteWatch = false
        }
        remotePathAuto = true
    }

    /** 正在把滑块和输入框互相同步，挡住回环。 */
    private var syncingThreads = false

    private fun setThreadsText(n: Int) {
        if (syncingThreads) return
        syncingThreads = true
        try {
            binding.threadsText.setText(n.toString())
            binding.threadsText.setSelection(binding.threadsText.text.length)
        } finally {
            syncingThreads = false
        }
    }

    /** 把输入框里的内容夹回 1~64，空的话按滑块当前值填回去。 */
    private fun normalizeThreads() {
        val n = binding.threadsText.text.toString().toIntOrNull()
        val fixed = if (n == null) {
            (binding.threadsBar.progress + 1).coerceIn(1, 64)
        } else {
            n.coerceIn(1, 64)
        }
        syncingThreads = true
        try {
            binding.threadsText.setText(fixed.toString())
        } finally {
            syncingThreads = false
        }
        binding.threadsBar.progress = fixed - 1
        saveTransferSettings()
    }

    /** 线程数。以输入框为准——用户敲的数字比特意去对齐滑块更权威。 */
    private fun threadCount(): Int =
        binding.threadsText.text.toString().toIntOrNull()?.coerceIn(1, 64)
            ?: (binding.threadsBar.progress + 1).coerceIn(1, 64)

    private fun saveTransferSettings() {
        prefs.edit()
            .putString(KEY_WIFI_HOST, binding.wifiHostInput.text.toString())
            .putString(KEY_WIFI_PORT, binding.wifiPortInput.text.toString())
            .putInt(KEY_THREADS, threadCount())
            .putString(KEY_REMOTE_PATH, binding.remotePathInput.text.toString())
            .putBoolean(KEY_REMOTE_AUTO, remotePathAuto)
            .putInt(KEY_TRANSPORT, transportChoice())
            // 终端端口单独存：它和文件传输那个不是一个东西，别互相覆盖。
            .putInt(KEY_WIFI_TERMINAL_PORT, wifiTerminalPort)
            .putBoolean(KEY_HOST_AUTO, wifiHostAuto)
            // 终端那个 IP 单独存：它和文件传输那个**可以不指向同一台机器**。
            .putString(KEY_PEER_HOST, binding.peerHostInput.text.toString())
            .putBoolean(KEY_PEER_HOST_AUTO, peerHostAuto)
            .putBoolean(KEY_PORT_AUTO, wifiPortAuto)
            .apply()
    }

    private fun restoreTransferSettings() {
        binding.wifiHostInput.setText(prefs.getString(KEY_WIFI_HOST, ""))
        binding.wifiPortInput.setText(
            prefs.getString(KEY_WIFI_PORT, DEFAULT_WIFI_PORT.toString())
        )
        binding.remotePathInput.setText(prefs.getString(KEY_REMOTE_PATH, ""))
        // 「自动填的」这个状态也要一起存：不然重启后会把上次自动填的名字
        // 当成用户自定义的，换文件时就不再跟着变了。
        remotePathAuto = prefs.getBoolean(KEY_REMOTE_AUTO, true)
        // 「自动填的」状态要一起存：否则重启后会把对端上次报来的地址
        // 当成用户自定义的，换个执行端就不再自动更新了。
        wifiHostAuto = prefs.getBoolean(KEY_HOST_AUTO, true)
        // 终端 IP：恢复上次的值；**没存过就留空**，连上哪台就自动填哪台。
        peerHostAuto = prefs.getBoolean(KEY_PEER_HOST_AUTO, true)
        suppressNetWatch = true
        try {
            binding.peerHostInput.setText(prefs.getString(KEY_PEER_HOST, ""))
        } finally {
            suppressNetWatch = false
        }
        wifiPortAuto = prefs.getBoolean(KEY_PORT_AUTO, true)
        wifiTerminalPort = prefs.getInt(KEY_WIFI_TERMINAL_PORT, DEFAULT_WIFI_TERMINAL_PORT)
        val t = prefs.getInt(KEY_TRANSPORT, 0)
        binding.transportSpinner.setSelection(
            transports.indexOfFirst { it.first == t }.coerceAtLeast(0)
        )
        // 恢复期间不要触发保存：那时候别的字段还是默认值（这个坑踩过）。
        restoringTransfer = true
        binding.threadsBar.progress = (prefs.getInt(KEY_THREADS, 1) - 1).coerceIn(0, 63)
        restoringTransfer = false
        // 滑块那一步已经通过监听器把数字填进输入框了，这里只是确保同步到位。
        setThreadsText(threadCount())
    }

    /** 打开系统文件选择器（允许多选）。 */
    private fun pickFile() {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            // 多选：一次挑好几个文件排队传。传输功能里这是最常用的场景
            // 之一（发一组照片、一批日志），一个一个选太磨人。
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
        runCatching { startActivityForResult(intent, REQ_PICK_FILE) }
            .onFailure { toast(getString(R.string.no_file_picked)) }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_PICK_FILE || resultCode != RESULT_OK) return

        // 多选时 URI 在 clipData 里；只选了一个才走 data.data。
        val uris = mutableListOf<android.net.Uri>()
        data?.clipData?.let { clip ->
            for (i in 0 until clip.itemCount) uris += clip.getItemAt(i).uri
        }
        if (uris.isEmpty()) data?.data?.let { uris += it }
        if (uris.isEmpty()) {
            toast(getString(R.string.no_file_picked))
            return
        }

        pickedUri = uris.first()
        uploadQueue.clear()
        queueTotal = uris.size
        queueDone = 0
        if (uris.size == 1) {
            startTransfer(upload = true)
        } else {
            // 第一个现在就发，其余排队。
            for (u in uris.drop(1)) uploadQueue.addLast(u)
            queueDone = 1
            binding.transferText.visibility = View.VISIBLE
            binding.transferText.text = getString(R.string.transfer_batch, 1, queueTotal)
            startTransfer(upload = true)
        }
    }

    /** 发起一次传输。进度靠轮询 Rust 侧的状态。 */
    private fun startTransfer(upload: Boolean) {
        val host = binding.wifiHostInput.text.toString().trim()
        val port = binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT

        // 传输方式按用户选的走。选不出来就明说哪条不可用，
        // **不要**默默换成另一条——用户明确选了「只用蓝牙」却走了 WiFi，
        // 那是更糟的体验。
        val useBluetooth = pickTransport()
        if (useBluetooth == null) {
            reportTransportUnavailable()
            return
        }
        if (useBluetooth && upload) {
            startBluetoothUpload()
            return
        }
        if (useBluetooth && !upload) {
            startBluetoothDownload()
            return
        }
        if (host.isEmpty()) {
            toast(getString(R.string.need_wifi_host))
            return
        }

        val remote = binding.remotePathInput.text.toString().trim()
        val localPath: String
        val remotePath: String
        if (upload) {
            // 测试入口直接给了路径就跳过文件选择器（见 handleAutoTransfer）。
            val hooked = pendingLocalPath
            pendingLocalPath = null
            // 批量队列里的下一个文件优先于 pickedUri。
            val queued = pendingUriOverride
            pendingUriOverride = null
            if (hooked != null) {
                localPath = hooked
            } else {
                val uri = queued ?: pickedUri ?: run {
                    toast(getString(R.string.no_file_picked))
                    return
                }
                localPath = copyToCache(uri) ?: run {
                    toast(getString(R.string.no_file_picked))
                    return
                }
            }
            // 远端名字的规则：**默认用文件自己的名字，但用户可以改**。
            //
            // 踩过的坑：这个框是会存盘的，上次传 `t64.bin` 就留下了。用户接着
            // 选了个 APK，结果传过去还叫 `t64.bin`——文件是对的、名字却是别人的。
            //
            // 所以用一个「这个值是不是系统自动填的」标记：
            // - 是自动填的 → 换文件时跟着换成新文件的名字
            // - 用户手动改过 → 尊重用户的输入，不动它
            remotePath = if (remotePathAuto || remote.isEmpty()) {
                java.io.File(localPath).name
            } else {
                remote
            }
        } else {
            if (remote.isEmpty()) {
                toast(getString(R.string.need_remote_path))
                return
            }
            remotePath = remote
            // 取回的文件名默认取远端文件名。
            //
            // **落在公共下载目录**，不是应用的 cache：cache 目录用户根本
            // 找不到（文件管理器里看不见），而且系统清缓存时会把它删掉。
            val name = remote.substringAfterLast('/').ifEmpty { "download.bin" }
            localPath = downloadTarget(name)
        }

        val rc = BshNative.nativeTransferStart(
            host,
            port,
            binding.tokenInput.text.toString(),
            localPath,
            remotePath,
            threadCount(),
            upload,
        )
        if (rc != 0) {
            toast(getString(R.string.transfer_busy))
            return
        }
        saveTransferSettings()
        // 这次用的是文件原名就继续保持「自动」状态，下次换文件跟着变；
        // 用户改过就固定下来。
        if (upload) {
            remotePathAuto = remotePath == java.io.File(localPath).name
        }
        lastTransferTarget = if (upload) remotePath else localPath
        binding.transferBar.visibility = View.VISIBLE
        binding.transferText.visibility = View.VISIBLE
        binding.transferText.text = getString(R.string.transfer_running)
        beginTransfer(Active.WIFI)
        startTransferPolling()
    }

    /**
     * 批量上传队列。
     *
     * 一次选多个文件时排队一个个传：每个文件内部仍然是多线程并行，
     * 但文件之间串行——同时传 5 个文件会互相抢带宽，反而都慢，
     * 而且进度条也没法表达「总体到哪了」。
     */
    private val uploadQueue = ArrayDeque<android.net.Uri>()
    private var queueTotal = 0
    private var queueDone = 0

    /**
     * 队列里还有就接着传下一个。
     *
     * 返回 true 表示「已经接了下一个，别急着报完成」。
     */
    private fun startNextQueuedUpload(): Boolean {
        val next = uploadQueue.removeFirstOrNull() ?: return false
        queueDone++
        pendingLocalPath = null
        pendingUriOverride = next
        binding.transferText.text =
            getString(R.string.transfer_batch, queueDone, queueTotal)
        ui.postDelayed({ startTransfer(true) }, 200)
        return true
    }

    /** 队列驱动的下一个文件（绕过 pickedUri）。 */
    private var pendingUriOverride: android.net.Uri? = null

    /**
     * 把选中的文件复制到应用缓存目录。
     *
     * 系统文件选择器给的是 `content://` URI，Rust 侧只会开普通路径，
     * 所以必须先落成真实文件。
     */
    private fun copyToCache(uri: android.net.Uri): String? = try {
        val name = queryDisplayName(uri) ?: "upload.bin"
        val out = java.io.File(cacheDir, name)
        contentResolver.openInputStream(uri)?.use { input ->
            out.outputStream().use { output -> input.copyTo(output) }
        }
        out.absolutePath
    } catch (_: Exception) {
        null
    }

    private fun queryDisplayName(uri: android.net.Uri): String? = try {
        contentResolver.query(uri, null, null, null, null)?.use { c ->
            val idx = c.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME)
            if (idx >= 0 && c.moveToFirst()) c.getString(idx) else null
        }
    } catch (_: Exception) {
        null
    }

    private val transferPoller = object : Runnable {
        override fun run() {
            val parts = BshNative.nativeTransferProgress().split('\t')
            val done = parts.getOrNull(0)?.toLongOrNull() ?: 0L
            val total = parts.getOrNull(1)?.toLongOrNull() ?: 0L
            val running = parts.getOrNull(2) == "1"
            val error = parts.getOrNull(3).orEmpty()

            // 采样照常喂（窗口才准），只是不急着画到屏幕上。
            if (total > 0 && shouldRefreshDisplay()) {
                val permille = (done * 1000 / total).toInt().coerceIn(0, 1000)
                binding.transferBar.progress = permille
                val suffix = rateEtaSuffix(done, total)
                binding.transferText.text = getString(
                    R.string.transfer_progress,
                    humanSize(done),
                    humanSize(total),
                    permille / 10,
                    threadCount(),
                ) + if (suffix.isEmpty()) "" else " · $suffix"
            }
            if (!running) {
                // 没成功就先别接着传下一个——可能是地址填错 / 对端没开，
                // 那样后面的文件只会一个个都失败，白等。
                if (error.isNotEmpty()) {
                    uploadQueue.clear()
                    queueTotal = 0
                    queueDone = 0
                } else if (startNextQueuedUpload()) {
                    return
                }
                endTransfer()
                binding.transferText.text = if (error.isNotEmpty()) {
                    error
                } else {
                    getString(
                        R.string.transfer_done,
                        humanSize(done),
                        threadCount(),
                    ) + "\n" + lastTransferTarget
                }
                return
            }
            ui.postDelayed(this, 300)
        }
    }

    /**
     * 下载文件落哪儿。
     *
     * 优先公共下载目录（文件管理器直接能看到，卸载 App 也不会连文件一起删）；
     * 没有「所有文件访问」权限时退回应用自己的外部目录——那个目录虽然深，
     * 但至少用户能通过 USB / 文件管理器找到，比 cache 强得多（cache 会被
     * 系统随时清掉）。
     */
    private fun downloadTarget(name: String): String {
        // 用户在本机那一栏写了目录就用它——**这就是「改目录直接落到写的位置」**，
        // 不用先去文件管理器建好目录。
        val typed = binding.localDirInput.text.toString().trim()
        if (typed.isNotEmpty()) {
            val dir = java.io.File(typed)
            if (dir.exists() || dir.mkdirs()) {
                return java.io.File(dir, name).absolutePath
            }
            toast(getString(R.string.local_dir_bad, typed))
            // 落回默认目录，而不是直接失败——用户至少还能拿到文件。
        }
        val publicDir = java.io.File(DOWNLOAD_DIR)
        val canUsePublic = if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.R) {
            android.os.Environment.isExternalStorageManager()
        } else {
            checkSelfPermission(android.Manifest.permission.WRITE_EXTERNAL_STORAGE) ==
                android.content.pm.PackageManager.PERMISSION_GRANTED
        }
        if (canUsePublic) {
            if (publicDir.exists() || publicDir.mkdirs()) {
                return java.io.File(publicDir, name).absolutePath
            }
        }
        val fallback = getExternalFilesDir(null) ?: filesDir
        return java.io.File(fallback, name).absolutePath
    }

    // -----------------------------------------------------------------------
    // 蓝牙文件上传
    //
    // 蓝牙只有一条链路，没法像 WiFi 那样开 N 条并行。这里用「泵」：
    // 每 4ms 让 Rust 推一块进发送队列，我们再把队列里的字节推进 socket。
    //
    // **必须自己推**：蓝牙读循环正阻塞在 input.read() 上（上传时对端不吭声），
    // 指望它顺手 flush 会直接卡死。
    // -----------------------------------------------------------------------

    private fun startBluetoothUpload() {
        // 测试入口直接给了路径就跳过文件选择器（见 handleAutoTransfer）。
        val hooked = pendingLocalPath
        pendingLocalPath = null
        val localPath = if (hooked != null) {
            hooked
        } else {
            val uri = pickedUri ?: run {
                toast(getString(R.string.no_file_picked))
                return
            }
            copyToCache(uri) ?: run {
                toast(getString(R.string.no_file_picked))
                return
            }
        }
        val h = link?.engineHandle() ?: 0L
        if (h == 0L) {
            toast(getString(R.string.transfer_link_lost))
            return
        }
        val name = binding.remotePathInput.text.toString().trim()
            .ifEmpty { java.io.File(localPath).name }

        val size = BshNative.nativeFileBeginUpload(h, localPath, name)
        if (size < 0) {
            toast(BshNative.nativeFileLastError())
            return
        }
        lastTransferTarget = name
        binding.transferBar.visibility = View.VISIBLE
        binding.transferText.visibility = View.VISIBLE
        binding.transferText.text = getString(R.string.transfer_running)
        beginTransfer(Active.BT_UP)
        ui.removeCallbacks(btUploadPoller)
        ui.post(btUploadPoller)
    }

    private val btUploadPoller = object : Runnable {
        override fun run() {
            val l = link
            val h = l?.engineHandle() ?: 0L
            if (h == 0L) {
                finishBluetoothUpload(getString(R.string.transfer_link_lost))
                return
            }

            // 取消：把引擎里排队的数据丢掉、收尾。**不关连接**——
            // 用户取消的是这次传输，不是这个会话。
            if (btCancelled) {
                finishBluetoothUpload(getString(R.string.transfer_cancelled))
                return
            }

            val rc = BshNative.nativeFilePump(h)
            // 推一块、就把队列里的字节写出去。顺序不能反：先推后写，
            // 否则队列会一直涨到高水位、泵自己把自己卡住。
            l?.flushPending()

            val parts = BshNative.nativeFileProgress().split('\t')
            val sent = parts.getOrNull(0)?.toLongOrNull() ?: 0L
            val total = parts.getOrNull(1)?.toLongOrNull() ?: 0L
            val finished = parts.getOrNull(2) == "1"

            if (total > 0 && shouldRefreshDisplay()) {
                val permille = (sent * 1000 / total).toInt().coerceIn(0, 1000)
                binding.transferBar.progress = permille
                val suffix = rateEtaSuffix(sent, total)
                binding.transferText.text = getString(
                    R.string.transfer_progress_bt,
                    humanSize(sent),
                    humanSize(total),
                    permille / 10,
                ) + if (suffix.isEmpty()) "" else " · $suffix"
            }

            if (rc < 0) {
                finishBluetoothUpload(BshNative.nativeFileLastError())
                return
            }
            if (rc == 0 && finished) {
                // 数据都推完了，但队列里可能还压着最后几块——等它排空，
                // 不然用户以为传完了、其实 socket 还没写完就断了。
                if ((l?.outboxLen() ?: 0) > 0) {
                    ui.postDelayed(this, 20)
                    return
                }
                finishBluetoothUpload(null)
                return
            }
            ui.postDelayed(this, 4)
        }
    }

    private fun finishBluetoothUpload(error: String?) {
        ui.removeCallbacks(btUploadPoller)
        BshNative.nativeFileReset()
        endTransfer()
        binding.transferText.text = error
            ?: (getString(R.string.transfer_done_bt, lastTransferTarget))
    }

    private fun startTransferPolling() {
        ui.removeCallbacks(transferPoller)
        ui.post(transferPoller)
    }

    private fun humanSize(bytes: Long): String = when {
        bytes >= 1024L * 1024 * 1024 -> "%.2f GB".format(bytes / 1073741824.0)
        bytes >= 1024L * 1024 -> "%.2f MB".format(bytes / 1048576.0)
        bytes >= 1024L -> "%.1f KB".format(bytes / 1024.0)
        else -> "$bytes B"
    }

    /**
     * 申请存储权限。
     *
     * 分三代：Android 11+ 要跳系统设置页开「所有文件访问」；6~10 是普通
     * 运行时弹窗；更早安装时就给了。选文件那一步其实不需要权限
     * （系统选择器给的是临时授权），要权限是为了把收到的文件写到公共目录。
     */
    private fun requestStoragePermission() {
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.R) {
            if (android.os.Environment.isExternalStorageManager()) {
                toast(getString(R.string.storage_ok))
                return
            }
            runCatching {
                startActivity(
                    Intent(android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
                        .setData(android.net.Uri.parse("package:$packageName"))
                )
            }.onFailure {
                runCatching {
                    startActivity(
                        Intent(android.provider.Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)
                    )
                }
            }
        } else {
            requestPermissions(
                arrayOf(
                    android.Manifest.permission.READ_EXTERNAL_STORAGE,
                    android.Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ),
                REQ_STORAGE,
            )
            toast(getString(R.string.storage_request))
        }
    }

    /** 正在从磁盘恢复传输设置，期间不要写回（否则会拿默认值覆盖真实值）。 */
    private var restoringTransfer = false

    /** 系统文件选择器选中的那个文件。 */
    private var pickedUri: android.net.Uri? = null

    /** 这次传输的本地落盘路径，传完显示给用户看。 */
    private var lastTransferTarget = ""

    /**
     * Activity 已经在前台时，`am start` 不会重建它，intent 从这里进来。
     *
     * **这是 adb 控制能不能用的关键**：不加这个，脚本第二次发命令就会
     * 得到一句 `Activity not started, intent has been delivered to currently
     * running top-most instance`，然后什么都不发生——静默失败，最难查。
     * （我自己在前面几轮测试里就被它坑了好几次。）
     */

    /**
     * 测试入口：用 Intent 直接发起一次传输，不用点界面。
     *
     * 为什么要开这个口子：`adb` 驱动界面**不可靠**——`input text` 进不去输入框、
     * 弹窗坐标会变、`uiautomator dump` 常常是旧快照。这条路径连着三次让
     * 「功能写完了但验不了」，比代码本身还费时间。
     *
     * 不传 `bsh_local` 就完全没影响（正常用户路径不变）。
     */
    /**
     * 处理新来的 adb 意图。
     *
     * **为什么放在 onResume 而不是 onNewIntent**：`Activity.onNewIntent` 的
     * 签名在不同 API 上不一致（老的是 `Intent`，新的是 `Intent?`），Kotlin 里
     * 写成可空参数在 Android 12 上根本不会覆盖到平台方法——它会**静默失效**，
     * 一点报错都没有。而 onNewIntent 之后一定会走 onResume，从这儿处理最稳。
     *
     * 处理完把标记取走，否则每次回到前台都会重跑一遍传输。
     */
    private fun maybeHandleAutoTransfer() {
        val i = intent ?: return
        // **长短参数名都要认。** 只查长名字的话，用短别名发的命令
        // （`--es f /sdcard/x`）会被这一行直接丢掉，什么都不会发生，
        // 而且没有任何日志——最难查的那种失败。
        // **必须覆盖所有能标识「这是一条命令」的参数。**
        // 之前只列了 a/f，结果 `--es r <路径> --ei u 0` 这种纯下载命令
        // 被这一行直接丢掉——没有反应、没有日志，查了很久。
        // 以后加新参数，记得也加到这里。
        val markers = listOf(
            "bsh_action", "a", "bsh_local", "f",
            "bsh_remote", "r", "bsh_connect", "c",
            "bsh_host", "h", "bsh_upload", "u",
        )
        if (markers.none { i.hasExtra(it) }) return
        val copy = Intent(i)
        for (m in markers) i.removeExtra(m)
        handleAutoTransfer(copy)
    }

    /**
     * Activity 已在前台时，新意图从这里进来。
     *
     * 关键是 [setIntent]：不调它的话 `getIntent()` 拿到的还是上一次那个，
     * 后面 onResume 里读到的就是旧意图——adb 发的第二条命令会静默丢失。
     *
     * 签名用**非空** `Intent`：Android 12 的平台方法就是非空的，写成可空
     * 在旧系统上根本覆盖不到，而且不会有任何编译报错。
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        maybeHandleAutoTransfer()
    }

    override fun onResume() {
        super.onResume()
        // Activity 已经在前台时，`am start` 不会重建它——意图从这里进来。
        // 少了这一步，adb 发的第二条命令会**静默无效**。
        maybeHandleAutoTransfer()
    }

    private fun handleAutoTransfer(incoming: Intent?) {
        val intent = incoming ?: return
        // 先处理**不需要文件**的几种 adb 动作，它们不该被 bsh_local 挡住。
        when ((intent.getStringExtra("a") ?: intent.getStringExtra("bsh_action"))?.lowercase()) {
            "list", "ls" -> {
                applyCommonExtras(intent)
                val path = (intent.getStringExtra("r") ?: intent.getStringExtra("bsh_remote")).orEmpty()
                ui.postDelayed({ adbList(path) }, 300)
                return
            }
            "report", "status" -> {
                // 这里也要灌参数——不然 `--es bsh_transport bt` 之类的
                // 传了等于没传，report 出来的还是上一次的状态（踩过）。
                applyCommonExtras(intent)
                ui.postDelayed({ adbReport() }, 300)
                return
            }
            "disconnect" -> {
                ui.postDelayed({ disconnect() }, 300)
                return
            }
        }

        val i = intent ?: return
        applyCommonExtras(i)
        val upload = (if (i.hasExtra("u")) i.getIntExtra("u", 1) else i.getIntExtra("bsh_upload", 1)) != 0
        // **下载不需要本地文件**：以前缺 bsh_local 就直接 return，
        // 于是「用 adb 发起一次下载」永远没反应，而且不报错。
        // 只有上传才必须给本地路径。
        val local = i.getStringExtra("f") ?: i.getStringExtra("bsh_local") ?: ""
        if (upload && local.isEmpty()) {
            Log.i(TAG, "BSH_CMD upload without local path, ignored")
            return
        }
        pendingLocalPath = local

        // `bsh_connect` = 先按地址连上蓝牙，再传。蓝牙上传必须先有连接，
        // 而点界面连蓝牙正是之前反复测不通的那一步。
        val addr = i.getStringExtra("c") ?: i.getStringExtra("bsh_connect")
        if (addr.isNullOrEmpty()) {
            ui.postDelayed({ startTransfer(upload) }, 500)
        } else {
            ui.postDelayed({ connectByAddress(addr, upload) }, 500)
        }
    }

    /** 把 Intent 里的通用字段灌进界面（adb 和正常操作走同一套代码）。 */
    private fun applyCommonExtras(intent: Intent) {
        // 程序自己填的不算「用户改过」，否则 adb 传一次参数就会把
        // 「自动填地址」永久关掉。
        // 短别名：adb 命令尽量短，手打不累。
        // `--es a list` 和 `--es bsh_action list` 等价，长的留着兼容旧脚本。
        fun s(short: String, long: String): String? =
            intent.getStringExtra(short) ?: intent.getStringExtra(long)
        fun i(short: String, long: String, def: Int): Int =
            if (intent.hasExtra(short)) intent.getIntExtra(short, def)
            else intent.getIntExtra(long, def)

        suppressNetWatch = true
        suppressRemoteWatch = true
        val remoteArg = s("r", "bsh_remote").orEmpty()
        try {
            binding.wifiHostInput.setText(s("h", "bsh_host").orEmpty())
            binding.wifiPortInput.setText(i("p", "bsh_port", DEFAULT_WIFI_PORT).toString())
            s("k", "bsh_token")?.let { binding.tokenInput.setText(it) }
            binding.remotePathInput.setText(remoteArg)
        } finally {
            suppressNetWatch = false
            suppressRemoteWatch = false
        }
        // 空的远端名 = 「用文件自己的名字」，那正是**自动模式**，
        // 不能算成用户自定义——否则换文件时名字就不再跟着变了。
        remotePathAuto = remoteArg.isEmpty()
        (if (intent.hasExtra("n")) intent.getIntExtra("n", 0) else intent.getIntExtra("bsh_threads", 0)).takeIf { it > 0 }?.let { n ->
            val v = n.coerceIn(1, 64)
            binding.threadsBar.progress = v - 1
            setThreadsText(v)
        }
        // 执行身份：none / root / shizuku（adb 那条路用字符串更好读）
        when (intent.getStringExtra("e") ?: intent.getStringExtra("bsh_elevate")) {
            "none", "0" -> binding.elevateSpinner.setSelection(0)
            "root", "su", "1" -> binding.elevateSpinner.setSelection(1)
            "shizuku", "rish", "2" -> binding.elevateSpinner.setSelection(2)
        }
        // 传输方式：auto / bt / wifi（adb 那条路用字符串更好读）
        when ((intent.getStringExtra("t") ?: intent.getStringExtra("bsh_transport"))?.lowercase()) {
            "bt", "bluetooth" -> binding.transportSpinner.setSelection(1)
            "wifi", "tcp" -> binding.transportSpinner.setSelection(2)
            "auto" -> binding.transportSpinner.setSelection(0)
        }
        // WiFi 地址 / 端口。无头调试时没人在界面上填，得能从命令行给。
        (intent.getStringExtra("h") ?: intent.getStringExtra("bsh_host"))?.let {
            if (it.isNotBlank()) {
                binding.wifiHostInput.setText(it)
                // 终端那个框也填上：命令行调试时两个都要能直接用
                // （平时它在界面上是独立的，这里只是省事）。
                binding.peerHostInput.setText(it)
                // 命令行给的是**明确指定**，别让对端报来的地址覆盖掉。
                wifiHostAuto = false
                peerHostAuto = false
            }
        }
        (intent.getStringExtra("p") ?: intent.getStringExtra("bsh_port"))?.let {
            if (it.isNotBlank()) {
                binding.wifiPortInput.setText(it)
                wifiPortAuto = false
            }
        }
    }

    /**
     * adb：列对端目录，结果打一行到 logcat。
     *
     * 无头场景下没人看界面，**日志才是唯一能拿到结果的地方**。
     */
    private fun adbList(path: String) {
        val useBluetooth = pickTransport()
        if (useBluetooth == null) {
            Log.i(TAG, "BSH_LIST error=transport-unavailable")
            reportTransportUnavailable()
            return
        }
        if (useBluetooth) {
            // 蓝牙是异步的，结果到了 onFileList 里再打。
            adbListPending = true
            if (link?.requestFileList(path) != true) {
                Log.i(TAG, "BSH_LIST error=not-connected")
                adbListPending = false
            }
        } else {
            val host = binding.wifiHostInput.text.toString().trim()
            val port = binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT
            val token = binding.tokenInput.text.toString()
            Thread {
                val text = BshNative.nativeWifiList(host, port, token, path)
                if (text.startsWith("!")) {
                    Log.i(TAG, "BSH_LIST error=${text.removePrefix("!")}")
                } else {
                    Log.i(TAG, "BSH_LIST\n$text")
                }
            }.start()
        }
    }

    /** adb：把当前状态打一行，方便脚本和调试读取。 */
    private fun adbReport() {
        Log.i(
            TAG,
            "BSH_STATUS connected=${if (btReady()) 1 else 0}" +
                " transport=${transportChoice()}" +
                " host=${binding.wifiHostInput.text}" +
                " port=${binding.wifiPortInput.text}" +
                " mode=$grantedMode" +
                " token_len=${binding.tokenInput.text.length}" +
                " threads=${threadCount()}" +
                " version=${appVersion()}",
        )
    }

    /** 请求是「adb list」发起的，结果要额外打一行日志。 */
    private var adbListPending = false

    /** 这次断开的原因（token 不对）已经告诉过用户了，别被技术细节覆盖。 */
    private var authExplained = false

    /** 把最近一次握手的完整信息摆出来。 */
    private fun showSessionInfo() {
        val body = if (lastSessionInfo.isNotEmpty()) {
            lastSessionInfo
        } else {
            getString(R.string.session_info_none)
        }
        android.app.AlertDialog.Builder(this)
            .setTitle(R.string.session_info)
            .setMessage(body)
            .setPositiveButton(R.string.browse_close, null)
            .show()
    }

    // =======================================================================
    // 长按条目：属性 / 复制到… / 移动到… / 下载
    // =======================================================================

    /** 「选目录」模式：不为 null 时表示正在给某个条目挑目标目录。 */
    private var browserPickMode: Pair<String, Boolean>? = null  // (源路径, 是否移动)

    private fun showEntryMenu(
        dir: String,
        name: String,
        isDir: Boolean,
        size: Long,
        mtime: Long,
    ) {
        val full = if (dir.endsWith("/")) "$dir$name" else "$dir/$name"
        val items = mutableListOf<String>()
        if (!isDir) items.add(getString(R.string.entry_download))
        items.add(getString(R.string.entry_copy))
        items.add(getString(R.string.entry_move))
        items.add(getString(R.string.entry_props))

        android.app.AlertDialog.Builder(this)
            .setTitle(name)
            .setItems(items.toTypedArray()) { _, which ->
                when (items[which]) {
                    getString(R.string.entry_props) -> showProperties(full, name, isDir, size, mtime)
                    getString(R.string.entry_download) -> {
                        binding.remotePathInput.setText(full)
                        remotePathAuto = false
                        toast(getString(R.string.browse_pick))
                    }
                    getString(R.string.entry_copy) -> startPickTarget(full, move = false)
                    getString(R.string.entry_move) -> startPickTarget(full, move = true)
                }
            }
            .show()
    }

    /** 属性对话框：名字、完整路径、类型、大小、修改时间。 */
    private fun showProperties(
        full: String,
        name: String,
        isDir: Boolean,
        size: Long,
        mtime: Long,
    ) {
        val when_ = if (mtime > 0) {
            java.text.SimpleDateFormat("yyyy-MM-dd HH:mm:ss", java.util.Locale.getDefault())
                .format(java.util.Date(mtime * 1000))
        } else {
            getString(R.string.prop_unknown)
        }
        val body = buildString {
            append(getString(R.string.prop_name)).append('：').append(name).append('\n')
            append(getString(R.string.prop_path)).append('：').append(full).append('\n')
            append(getString(R.string.prop_type)).append('：')
                .append(getString(if (isDir) R.string.prop_type_dir else R.string.prop_type_file))
                .append('\n')
            if (!isDir) {
                append(getString(R.string.prop_size)).append('：').append(humanSize(size))
                    .append(" (").append(size).append(" 字节)\n")
            }
            append(getString(R.string.prop_mtime)).append('：').append(when_)
        }
        android.app.AlertDialog.Builder(this)
            .setTitle(R.string.entry_props)
            .setMessage(body)
            .setPositiveButton(R.string.browse_close, null)
            .show()
    }

    /** 开始挑目标目录：把浏览器切成「选目录」模式。 */
    private fun startPickTarget(from: String, move: Boolean) {
        browserPickMode = from to move
        toast(getString(if (move) R.string.pick_target_move else R.string.pick_target_copy))
        openBrowser("")
    }

    /** 在「选目录」模式下点了某个目录。 */
    private fun confirmPick(dir: String, name: String) {
        val pick = browserPickMode ?: return
        browserPickMode = null
        val target = if (dir.endsWith("/")) "$dir$name" else "$dir/$name"
        browserDialog?.dismiss()
        startCopy(pick.first, target, pick.second)
    }

    /**
     * 让对端**就地**复制 / 移动。
     *
     * 文件不离开对端——比「下载再上传」快几个数量级，几十 GB 的东西
     * 也可能只是一次 rename。
     */
    private fun startCopy(from: String, to: String, move: Boolean) {
        val useBluetooth = pickTransport()
        if (useBluetooth == null) {
            reportTransportUnavailable()
            return
        }
        copyPendingFrom = from
        if (useBluetooth) {
            copyPending = true
            if (link?.requestFileCopy(from, to, move) != true) {
                copyPending = false
                toast(getString(R.string.transfer_link_lost))
            }
        } else {
            val host = binding.wifiHostInput.text.toString().trim()
            val port = binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT
            val token = binding.tokenInput.text.toString()
            Thread {
                val r = BshNative.nativeWifiCopy(host, port, token, from, to, move)
                ui.post { onCopyResult(r) }
            }.start()
        }
    }

    /**
     * 蓝牙那条路的 `FILE_OK`。
     *
     * **注意：`FileOk` 是所有文件操作共用的回复**——`FileStat`（问大小）、
     * `FileGet`（下载起始）、`FileCopy` 都发它。所以不能见到就当复制成功，
     * 否则下载一完成就莫名其妙弹出文件浏览器。
     * 只有我们自己刚发起过复制时才算数。
     */
    override fun onFileOk(payload: String) {
        val parts = payload.split('\t')
        // 下载时服务端**先回一条 FileOk**，里面是文件总大小。
        // 蓝牙下载之前一直显示 `352 KB / ?`，就是因为把它丢了——
        // 没有总数就算不出预估时间。
        if (active == Active.BT_DOWN && !copyPending) {
            val size = parts.getOrNull(0)?.toLongOrNull() ?: 0L
            if (size > 0 && btDownloadTotal <= 0) {
                btDownloadTotal = size
                Log.i(TAG, "BSH_DOWNLOAD total=$size")
                ui.post { updateTargetInfo() }
            }
            return
        }
        if (!copyPending) return
        copyPending = false
        // payload 是 `"大小\t偏移\t最终路径"`
        val path = payload.split('\t').getOrNull(2).orEmpty()
        ui.post {
            if (path.isNotEmpty()) onCopyResult(path) else onCopyResult(getString(R.string.copy_failed))
        }
    }

    private fun onCopyResult(result: String) {
        if (result.startsWith("!")) {
            toast(result.removePrefix("!"))
            return
        }
        Log.i(TAG, "BSH_COPY ok=$result")
        toast(getString(R.string.copy_done, result))
        // 浏览器本来就开着（用户是在里面长按的），**只刷新内容，不要再 show 一次**
        // ——点完复制又弹一层窗，很烦。
        if (browserDialog?.isShowing == true) refreshBrowser()
    }

    private var copyPendingFrom = ""

    /** 有蓝牙复制在路上。只有它为 true 时 `onFileOk` 才算复制结果。 */
    private var copyPending = false

    // -----------------------------------------------------------------------
    // 取消传输
    //
    // 三条路（WiFi / 蓝牙上传 / 蓝牙下载）各自有不同的停法，所以要记住
    // 当前是哪一条在跑，取消时按它分派。
    // -----------------------------------------------------------------------

    private enum class Active { NONE, WIFI, BT_UP, BT_DOWN }

    private var active = Active.NONE
    /** 蓝牙上传/下载的取消标记，由各自的循环检查。 */
    private var btCancelled = false

    /** 开始一次传输：亮出进度条和取消按钮。 */
    private fun beginTransfer(which: Active) {
        active = which
        btCancelled = false
        resetRate()
        binding.transferBar.visibility = View.VISIBLE
        binding.transferBar.progress = 0
        binding.transferText.visibility = View.VISIBLE
        binding.cancelTransferButton.visibility = View.VISIBLE
        updateTargetInfo()
    }

    /** 传输结束（不管成功、失败还是取消）：收起进度条和取消按钮。 */
    private fun endTransfer() {
        active = Active.NONE
        binding.transferBar.visibility = View.GONE
        binding.cancelTransferButton.visibility = View.GONE
    }

    /**
     * 取消当前传输。
     *
     * 三条路的停法不一样：
     * - WiFi：给 worker 打标记，它们在下一个块边界自己收手（不掐连接，
     *   否则会留下半截文件）
     * - 蓝牙上传：标记一下，泵循环下一次迭代就退出
     * - 蓝牙下载：标记一下，收到的块直接丢掉，再把已经写下的部分收尾
     */
    private fun cancelActiveTransfer() {
        Log.i(TAG, "BSH_CANCEL active=$active")
        when (active) {
            Active.WIFI -> {
                val running = BshNative.nativeTransferCancel()
                binding.transferText.text = getString(R.string.transfer_cancelling)
                if (running == 0) endTransfer()
            }
            Active.BT_UP -> {
                btCancelled = true
                finishBluetoothUpload(getString(R.string.transfer_cancelled))
            }
            Active.BT_DOWN -> {
                btCancelled = true
                finishBluetoothDownload(getString(R.string.transfer_cancelled))
            }
            Active.NONE -> endTransfer()
        }
    }

    /** 重新列当前目录，不动对话框本身。 */
    private fun refreshBrowser() {
        val path = browserPath
        if (path.isEmpty() && browserRows == null) return
        val useBluetooth = pickTransport() ?: return
        if (useBluetooth) {
            link?.requestFileList(path)
        } else {
            val host = binding.wifiHostInput.text.toString().trim()
            val port = binding.wifiPortInput.text.toString().toIntOrNull() ?: DEFAULT_WIFI_PORT
            val token = binding.tokenInput.text.toString()
            Thread {
                val text = BshNative.nativeWifiList(host, port, token, path)
                ui.post { if (browserDialog?.isShowing == true) renderBrowser(text) }
            }.start()
        }
    }

    /**
     * 按 MAC 地址直接连（测试入口用）。
     *
     * 用 `adapter.getRemoteDevice` 而不是去列表里找：设备可能因为
     * 「隐藏音频设备」之类的过滤没进下拉框，按地址拿最直接。
     */
    private fun connectByAddress(address: String, thenUpload: Boolean) {
        // 连接路径一定要有日志：失败了界面上只有一句「连接断开」，
        // 不知道卡在哪一步——之前查这个问题就吃了这个亏。
        Log.i(TAG, "BSH_CONNECT start addr=$address upload=$thenUpload")
        val adapter = android.bluetooth.BluetoothAdapter.getDefaultAdapter()
        if (adapter == null) {
            toast(getString(R.string.reason_no_adapter))
            return
        }
        val device = try {
            adapter.getRemoteDevice(address)
        } catch (e: IllegalArgumentException) {
            toast("地址不合法: $address")
            return
        }
        pendingTransferAfterConnect = true
        pendingIsUpload = thenUpload
        connectTo(device)
    }

    /** 连上之后要不要自动接着发文件（测试入口用）。 */
    /** 连上之后要自动发起一次传输。 */
    private var pendingTransferAfterConnect = false
    /** 那次传输是上传还是下载。 */
    private var pendingIsUpload = true

    /** 测试入口指定的本地路径（跳过文件选择器）。 */
    private var pendingLocalPath: String? = null

    /**
     * 右上角「⋮」里的设置菜单。
     *
     * 五个开关（允许空 token / 不限超时 / 常驻 shell / 输入法收起输入框 /
     * 隐藏音频设备）都是「设一次就不动」的配置，摆在主界面上只占地方。
     *
     * 菜单项**直接读写背后那几个 CheckBox 的 isChecked**——它们还在布局里，
     * 只是设成了 gone。这样每个开关原有的监听、持久化、联动（比如切常驻 shell
     * 会自动用新模式重连）全都不用改，菜单只是换了个入口。
     */
    private fun showSettingsMenu(anchor: View) {
        val popup = android.widget.PopupMenu(this, anchor)
        val items = listOf(
            R.string.allow_empty_token to binding.allowEmptyTokenCheck,
            R.string.timeout_unlimited to binding.unlimitedTimeoutCheck,
            R.string.shell_mode to binding.shellModeCheck,
            R.string.collapse_input_on_ime to binding.collapseInputCheck,
            R.string.hide_audio_devices to binding.hideAudioCheck,
        )
        items.forEachIndexed { index, (labelRes, check) ->
            popup.menu.add(android.view.Menu.NONE, index, index, labelRes).apply {
                isCheckable = true
                isChecked = check.isChecked
            }
        }
        // 「会话信息」：PTY 模式下终端里不能写这些（会被远端 shell 的
        // 提示符盖掉），状态栏又是单行截断的，所以给一个完整可看的地方。
        // 注意 ID 不能撞：菜单项按 ID 分派，撞了后面那个永远点不到。
        val infoItemId = items.size
        popup.menu.add(android.view.Menu.NONE, infoItemId, infoItemId, R.string.session_info)
        // 存储权限也收进来：它不是日常操作，点一次授权就够了，
        // 摆在传输面板里白占一块地方。
        val storageItemId = items.size + 1
        popup.menu.add(android.view.Menu.NONE, storageItemId, storageItemId, R.string.menu_storage)
        // 「清屏」从输入框那排挪过来了：它不是日常动作，和「发送 / 取消」
        // 挤在同一行只会让三个按钮都变窄。
        val clearItemId = items.size + 2
        popup.menu.add(android.view.Menu.NONE, clearItemId, clearItemId, R.string.clear)
        // 这里以前还有个「文件传输」开关。有了底部标签栏之后它就是**重复的
        // 入口**——同一个动作摆两个地方，用户还得猜哪个是真的，删掉。
        popup.setOnMenuItemClickListener { item ->
            if (item.itemId == infoItemId) {
                showSessionInfo()
                return@setOnMenuItemClickListener true
            }
            if (item.itemId == storageItemId) {
                requestStoragePermission()
                return@setOnMenuItemClickListener true
            }
            if (item.itemId == clearItemId) {
                binding.terminalView.clear()
                return@setOnMenuItemClickListener true
            }
            val check = items.getOrNull(item.itemId)?.second
                ?: return@setOnMenuItemClickListener false
            // 取反即可：监听器会把该做的事都做掉。
            check.isChecked = !check.isChecked
            true
        }
        popup.show()
    }

    private fun setStatus(text: String) {
        binding.statusText.text = text
    }

    private fun toast(text: String) {
        Toast.makeText(this, text, Toast.LENGTH_SHORT).show()
    }

    companion object {
        /** 会话模式，对应 `bshell_proto::SessionMode`。 */
        const val MODE_EXEC = 0
        const val MODE_SHELL = 1

        private const val PREFS_NAME = "bsh-client-settings"
        private const val KEY_TOKEN = "token"

        /**
         * 执行身份选项：0 普通 / 1 root / 2 Shizuku。
         *
         * **由客户端点名**——服务端只负责「有没有」这个能力（探到 su 就有 root、
         * Shizuku 授权了就有 shell 身份），用哪个是每次连接的选择。同一台执行端
         * 被不同客户端连的时候各选各的，所以这个开关在客户端。
         */
        private const val KEY_ELEVATE = "elevate"

        /** 设备下拉里「手动输入 IP」那一条的位置：永远是第一条。 */
        const val MANUAL_IP_INDEX = 0

        private const val KEY_PEER_HOST = "peer_host"
        private const val KEY_PEER_HOST_AUTO = "peer_host_auto"

        /** 远端退出后重连前的等待：让服务端先清理完旧会话。 */
        private const val RECONNECT_DELAY_MS = 400L

        /** 连接活过这么久，就算「正常使用」——再次退出时清零连续计数。 */
        private const val RAPID_EXIT_WINDOW_MS = 10_000L

        /** 连续「刚连上就退出」到这个次数就不再自动重连，免得死循环。 */
        private const val MAX_RAPID_EXITS = 3

        /** 终端通道默认端口。执行端那边文件传输是 8899、终端是 8900。 */
        private const val DEFAULT_WIFI_TERMINAL_PORT = 8900

        private const val KEY_WIFI_TERMINAL_PORT = "wifi_terminal_port"
        private const val KEY_DEVICE = "device"
        private const val KEY_DEVICE_NAME = "deviceName"
        private const val KEY_SHELL_MODE = "shellMode"
        private const val KEY_ALLOW_EMPTY = "allowEmptyToken"
        private const val KEY_COLLAPSE_INPUT = "collapseInputOnFocus"
        private const val KEY_HIDE_AUDIO = "hideAudioDevices"

        // WiFi 文件传输
        private const val KEY_WIFI_HOST = "wifiHost"
        private const val KEY_WIFI_PORT = "wifiPort"
        private const val KEY_THREADS = "transferThreads"
        private const val KEY_REMOTE_PATH = "remotePath"
        /** 远端名字是不是系统自动填的（用户没改过）。 */
        private const val KEY_REMOTE_AUTO = "remotePathAuto"

        /** 传输方式：0 自动、1 只蓝牙、2 只 WiFi。 */
        private const val KEY_TRANSPORT = "transport"

        /**
         * 速率采样窗口。
         *
         * 3 秒时实测仍然在跳（蓝牙 134~203 KB/s、预估 50秒~2分2秒 来回蹦），
         * 因为蓝牙本身是突发式的：两三秒里可能正好赶上一次密集发送或一次空档。
         * 拉到 8 秒，这种短时突发就被平均掉了。
         *
         * 代价是对**真实**的速度变化反应慢 8 秒——对一次要跑几分钟的传输
         * 来说完全可以接受，总比数字乱跳让人怀疑卡住了强。
         */
        private const val RATE_WINDOW_MS = 8000L

        /** WiFi 地址/端口是不是系统自动填的（用户没改过）。 */
        private const val KEY_HOST_AUTO = "wifiHostAuto"
        private const val KEY_PORT_AUTO = "wifiPortAuto"

        /**
         * logcat 标签。adb 控制那条路的结果都打在这个标签下，
         * 脚本 `logcat -s BshClient` 就能拿到。
         */
        const val TAG = "BshClient"

        /** `ErrorCode::Unauthorized`：握手被服务端拒绝（token 不对）。 */
        private const val ERROR_UNAUTHORIZED = 2

        /** 选文件的请求码。 */
        private const val REQ_PICK_FILE = 2001
        private const val REQ_STORAGE = 2002

        /** 服务端 WiFi 通道的默认端口，和执行端界面上的默认值一致。 */
        private const val DEFAULT_WIFI_PORT = 8899

        /** 收到的文件默认落这儿——和执行端的接收目录保持一致，方便用户找。 */
        private const val DOWNLOAD_DIR = "/sdcard/Download/BluetoothShell"
    }
}
