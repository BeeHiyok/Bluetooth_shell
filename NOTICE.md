声明与来源
（本文件原名 NOTICE.md，随安装包一同分发；应用内「声明与来源」页显示的就是它）

本文件适用于随本安装包（APK）一同分发的软件（以下称"本软件"）。

本软件的版权与许可条款见同目录下的 LICENSE；随包分发的第三方开源组件清单及其许可全文见
oss-licenses.txt。上述两份文件与本文件共同构成本软件的完整声明，随包分发时应一并保留。

——————————————————————————————————————————————

一、软件与权利归属

1. 本软件为蓝牙命令工具的安卓客户端（-m 版本），应用包名为 com.bshell.sender.miuix。
   版权所有 © 2026 zhanr。
2. 本软件是自由软件，以 GPL-3.0-only 许可开源分发，完整对应的源代码随本仓库提供。
3. 本软件与本工具的其他发行版本相互独立，应用包名不同，可同时安装，互不覆盖。
4. 本软件不是任何第三方组织或公司的官方产品。除著作权人外，本软件与任何组织或个人
   不存在隶属、赞助或背书关系。

二、许可与义务

1. 本软件以 GNU 通用公共许可证第 3 版（GPL-3.0-only）授权，全文见 LICENSE。
   您可以自由地运行、研究、修改并再分发本软件；再分发时须遵守 GPL-3.0 的条款，包括
   提供对应源代码、保留版权与许可声明、并以同样的许可授权您的修改版本。
2. 依 GPL-3.0 第 10 条，您不得对本软件已经授予的权利附加任何进一步限制。
3. 本软件按"现状"提供，不附带任何担保；责任限制见 LICENSE（GPL-3.0 第 15、16 条）
   与本文第八节。
4. 版本号规则：本支版本以本工具主线版本为起点，按补丁位递增并附加 -m 后缀；
   本软件的对外正式发布版本为 1.50.0-m。
5. 1.43.96-m 及更早的版本曾以专有许可分发，其许可条款不因本次变更而追溯改变；
   自 1.43.97-m 起，本项目以 GPL-3.0-only 开源，旧版本安装包不再分发。

三、第三方组件与来源

1. 本软件包含第三方开源组件。上述组件的著作权归其各自作者所有，并仍受其各自许可约束；
   本软件的许可不改变上述组件的许可条款。
2. 随包分发的第三方组件清单及其许可全文见 oss-licenses.txt；其中：
   · 界面组件库 MIUIX（top.yukonga.miuix.kmp）等 —— Apache-2.0；
   · AndroidX / Jetpack Compose 等 —— Apache-2.0；
   · 其余组件的许可见 oss-licenses.txt 中各自的条目。
3. 终端仿真部分**直接使用了 Termux 项目的代码**，明细如下：

   来源项目：termux/termux-app（https://github.com/termux/termux-app）
   引用模块：terminal-emulator、terminal-view
   上游版本：commit 8629e632fcb95da272221be327db653fb24befe9（2026-09-26）
   许可：Apache-2.0（依据上游 LICENSE.md 的例外声明；该两模块源自
         jackpal/Android-Terminal-Emulator，其源头又来自 Android 开源项目 AOSP）
   许可副本：licenses/Apache-2.0.txt
   引入范围：包 com.termux.terminal 与 com.termux.view 下的源码与资源
         （TerminalEmulator、TerminalBuffer、TerminalRow、TerminalOutput、TextStyle、
         WcWidth、TerminalColors、TerminalColorScheme、ByteQueue、Logger、AndroidUtils、
         KeyHandler、TerminalBitmap、TerminalSixel、ITermImage、TerminalSessionClient、
         TerminalView、TerminalRenderer、TerminalViewClient、GestureAndScaleRecognizer、
         support/、textselection/ 及其 res/ 资源）。
   本项目的修改（依 Apache-2.0 第 4 条声明）：
         ① 未引入上游的 JNI 与 C 代码（JNI.java、src/main/jni/*）——本项目的终端会话
            与 pty 由自有的 Rust 核心负责；
         ② 上游 TerminalSession 中"创建/管理子进程、读写 pty"的部分被替换为本项目
            会话层的适配实现（其余对 TerminalView 暴露的方法与语义保持一致）；
         ③ 终端视图的滚动/顶行行为有四处修改（同一件事：**折行提示符不能只剩后半截**）：
            `TerminalView.doScroll(...)` 改为拖动不再翻进回滚历史，
            并吸附到逻辑行起点（`alignToLogicalLineStart`）；
            `TerminalView.onScreenUpdated(boolean)` 每次输出都吸附到逻辑行起点；
            新增私有方法 `alignToLogicalLineStart(int)`；
            `TerminalView.setTopRow(int, boolean)` 把顶行夹到合法区间 `[-hist, 0]`。
            ——原因见本项目文档 §36.15 / §36.17 / §36.20；
         ④ 除 ①②③ 之外，终端仿真、渲染与文本选择逻辑本身未作改动。
   上述文件均保留其原始版权声明与许可头。
4. 分发本软件（含再分发安装包与修改版本）时，必须完整保留 LICENSE、本文件、
   licenses/Apache-2.0.txt 与 oss-licenses.txt，不得删除或篡改。

四、商标与关联

1. MIUI / 小米 是小米公司的商标与产品名称；MIUIX 为社区开源项目，非小米官方产品。
   本软件使用 MIUIX 库并采用 MIUI 风格界面，但与小米公司无任何关联，未获其授权、
   赞助或背书。
2. Termux 是 Termux 项目及其贡献者的名称与商标。本软件在终端仿真部分使用了 Termux
   的开源代码（见第三节），但**与 Termux 项目没有任何隶属、赞助或背书关系**，
   也未获得其授权；Termux 项目不对本软件承担任何责任。
3. Shizuku 等名称分属其各自作者或组织。本软件可选地使用 Shizuku 以 shell 身份执行命令，
   使用者需另行安装并授权。
4. 除第三节明确列出的组件外，本软件未复制其他第三方项目的代码；界面图标为本项目自行绘制。

五、隐私与数据

1. 本软件不收集、不上传任何个人数据，亦不包含统计、广告或崩溃上报组件；
   本软件无账号体系、无登录流程、无云端服务。
2. 数据仅在本机与使用者自行配置的对端设备之间传输，传输方式为蓝牙 RFCOMM
   或使用者指定的 IP 与端口。
3. 本软件在本机保存的内容限于连接设置（已选设备标识、对端地址与端口、认证令牌、
   超时与界面偏好等），保存于应用私有存储中。认证令牌仅用于与对端握手认证，
   不会发送给对端以外的任何一方。
4. 卸载本软件即清除其全部私有数据；著作权人不保留任何服务端或云端副本。

六、权限与用途

蓝牙类
  BLUETOOTH、BLUETOOTH_ADMIN（Android 11 及以下）
  BLUETOOTH_CONNECT、BLUETOOTH_SCAN（已声明 neverForLocation）
  BLUETOOTH_ADVERTISE
  用途：发现、配对并连接使用者选择的蓝牙对端；通过低功耗蓝牙广播本机地址与端口，
  供客户端在扫描阶段发现。扫描结果不用于推断位置。

网络类
  INTERNET、ACCESS_NETWORK_STATE、ACCESS_WIFI_STATE
  用途：建立与使用者指定对端之间的 WiFi/TCP 链路。

存储类
  READ_EXTERNAL_STORAGE（Android 12 及以下）、WRITE_EXTERNAL_STORAGE（Android 10 及以下）
  READ_MEDIA_IMAGES、READ_MEDIA_VIDEO、READ_MEDIA_AUDIO、READ_MEDIA_VISUAL_USER_SELECTED
  MANAGE_EXTERNAL_STORAGE（"所有文件访问"）
  用途：读取使用者选择的文件、写入使用者指定的目录。其中"所有文件访问"为可选权限；
  未授予时，文件写入应用私有目录。

通知与后台
  POST_NOTIFICATIONS（Android 13 及以上）
  FOREGROUND_SERVICE、FOREGROUND_SERVICE_DATA_SYNC
  WAKE_LOCK、REQUEST_IGNORE_BATTERY_OPTIMIZATIONS
  用途：传输与会话进行中的状态提示；传输大文件时维持前台服务，避免被系统中途回收
  或休眠中断。后两项由执行端使用。

可选提权
  moe.shizuku.manager.permission.API_V23
  用途：使用 Shizuku 以 shell 身份执行命令。需使用者另行安装并授权 Shizuku。

七、使用与安全

1. 本软件用于管理使用者本人拥有或已获授权的设备。使用者应自行确认其使用行为符合
   当地法律法规及设备政策，不得将本软件用于未获授权的设备。
2. 执行端支持以 root 或 Shizuku 身份提权执行命令，由此产生的一切后果由使用者承担。
3. 命令拒绝列表仅用于降低误操作风险，不构成安全边界。实际的安全边界取决于
   设备配对范围与认证令牌的保密性。建议使用高强度令牌，并在不使用时关闭执行端监听。

八、免责与责任限制

本软件按"现状"提供，不附带任何明示或默示的担保；在适用法律允许的最大范围内，
著作权人不对因使用或无法使用本软件而产生的任何损害承担责任。
具体条款以 LICENSE（GPL-3.0 第 15、16 条）为准。

九、版本与变更

1. 当前对外测试版本形如 1.43.z-m；对外正式发布版本为 1.50.0-m。
2. 本文件随软件版本更新。最近一次修订：2026-10-05（随 1.43.97-m 转为 GPL-3.0 开源，
   并载明 Termux 终端代码的来源、许可与修改）。
