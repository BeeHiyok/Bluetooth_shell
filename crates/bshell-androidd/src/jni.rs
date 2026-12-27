//! Hand written JNI bridge for the Android **execution end**.
//!
//! Surface: `com.bshell.server.BshNative`. The plumbing (types, function table,
//! marshalling) comes from `bshell-jni`, the same crate the client uses, so a
//! slot index can never drift between the two apps.
//!
//! Kotlin owns the `BluetoothServerSocket`; every accepted connection is pumped
//! through [`bshell_androidd::AndroidServer::feed`] / `take_out`.

use std::path::PathBuf;

use bshell_core::ModePolicy;
use bshell_jni::{
    read_bytes, read_string, throw, write_bytes, write_string, JByteArray, JClass, JInt, JLong,
    JString, JNIEnvPtr,
};

use crate::{AndroidServer, ServerSettings};

/// 把一个句柄还原成 `&mut AndroidServer`。
///
/// 只有 `nativeServerStart` 需要 `&mut`（它要换掉那对管道）；其余方法都只读。
unsafe fn server<'a>(handle: JLong) -> Option<&'a AndroidServer> {
    if handle == 0 {
        None
    } else {
        Some(&*(handle as usize as *const AndroidServer))
    }
}

unsafe fn server_mut<'a>(handle: JLong) -> Option<&'a mut AndroidServer> {
    if handle == 0 {
        None
    } else {
        Some(&mut *(handle as usize as *mut AndroidServer))
    }
}

/// `mode` 参数：0 = auto，1 = exec，2 = shell。
fn mode_from_int(mode: JInt) -> ModePolicy {
    match mode {
        1 => ModePolicy::Exec,
        2 => ModePolicy::Shell,
        _ => ModePolicy::Auto,
    }
}

macro_rules! with_server {
    ($env:expr, $handle:expr, $name:expr, |$server:ident| $body:expr) => {{
        match unsafe { server($handle) } {
            Some($server) => $body,
            None => {
                unsafe {
                    throw(
                        $env,
                        "java/lang/IllegalStateException",
                        concat!($name, ": the server handle is not valid"),
                    )
                };
                Default::default()
            }
        }
    }};
}

/// WiFi 启动失败的原因要传到 Kotlin 侧才能显示给用户。
///
/// 走的是 JNI 的 `ExceptionDescribe` 太重，这里简单地打到 stderr——
/// Kotlin 那边看到返回 0 就知道失败了，具体原因在 logcat 里。
fn log_error(msg: &str) {
    eprintln!("bsh-server: {msg}");
}

// ---------------------------------------------------------------------------
// exported native methods (Kotlin object com.bshell.server.BshNative)
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerNew(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JLong {
    Box::into_raw(Box::new(AndroidServer::new())) as usize as JLong
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerFree(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    if handle != 0 {
        let server = handle as usize as *mut AndroidServer;
        // 对端可能还连着；先让会话收尾再释放。
        (*server).close();
        drop(Box::from_raw(server));
    }
}

/// 探测设备上能不能拿到 root。
///
/// **会阻塞**（Magisk 第一次授权会弹窗等用户点），Kotlin 必须放到后台线程调。
///
/// 返回三段用 `\u{1}` 分隔的字符串：可用(0/1)、su 路径、说明。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeProbeRoot(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    let probe = crate::probe_root();
    // 字段：可用 / su 路径 / 失败原因 / 管理器名 / 版本码。
    // 管理器名和版本码放最后，老界面读到空串也不会错位。
    let payload = format!(
        "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
        u8::from(probe.available),
        probe.su_path.unwrap_or_default(),
        probe.detail,
        probe.manager.unwrap_or_default(),
        probe.version.unwrap_or_default()
    );
    write_string(env, &payload)
}

/// 设置日志文件。空白路径表示不落盘。
///
/// 运行中调用也是安全的：只影响下一次 `start()`，不会打断当前会话。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerSetLog(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    path: JString,
) -> JInt {
    let path = read_string(env, path);
    with_server!(env, handle, "nativeServerSetLog", |s| {
        s.set_log_file(if path.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(path.trim()))
        });
        0
    })
}

/// 设置**保活会话**落在哪儿。
///
/// `dir` 是**父目录**（安卓上传 App 的 `filesDir`），core 会在它下面建
/// `sessions/`，日志落到 `<dir>/sessions/<id>.log`。
///
/// `ring_bytes` 传 0 = 用 core 的默认 512 KiB。**这是唯一的一个上限**：
/// 会话数量、日志文件大小都不设上限（用户明确要求）。
///
/// 和 `nativeServerSetLog` 一样，运行中调用只影响下一次 `start()`。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerSetSessions(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    dir: JString,
    ring_bytes: JInt,
) -> JInt {
    let dir = read_string(env, dir);
    with_server!(env, handle, "nativeServerSetSessions", |s| {
        s.set_session_dir(
            if dir.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(dir.trim()))
            },
            if ring_bytes <= 0 { 0 } else { ring_bytes as usize },
        );
        0
    })
}

/// 配一次**进程级**的保活会话表。Kotlin 在起监听/接连接之前调。
///
/// * `dir` —— 会话目录的**父**目录（安卓上是 `filesDir`）。
/// * `keepalive` —— 「会话保活」总开关（默认开）。
/// * `no_keepalive_privileged` —— 「特权（root / Shizuku）会话不保活」（默认关）。
/// * `log_path` —— 会话表自己的日志落哪儿；空串 = 只进 logcat。
///
/// 返回 1 = 这次真的把表建出来了（第一次），0 = 表已经在了（只更新了开关）。
/// **表一旦建出来就活到进程结束**，不会因为服务 stop/start 而重建——
/// 重建就等于把里面的会话扔了，那正是保活要避免的事。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsConfigure(
    env: JNIEnvPtr,
    _class: JClass,
    dir: JString,
    keepalive: u8,
    no_keepalive_privileged: u8,
    log_path: JString,
) -> JInt {
    let dir = read_string(env, dir);
    let log_path = read_string(env, log_path);
    let created = crate::sessions::configure(
        &dir,
        keepalive != 0,
        no_keepalive_privileged != 0,
        &log_path,
    );
    JInt::from(created)
}
/// 存活会话的汇总，字段用 `\u{1}` 分隔：
///
/// ```text
/// boot \u{1} count \u{1} log_bytes \u{1} ring_bytes \u{1} attached
///      \u{1} keepalive \u{1} no_keepalive_privileged \u{1} dir
/// ```
///
/// `boot` 是本进程的开机号：客户端凭它区分
/// 「会话真的结束了」和「执行端重启过，会话一个都不剩了」。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsSummary(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    write_string(env, &crate::sessions::state().to_payload())
}

/// 每个会话一行机器可读的元数据（`key=value`，空格分隔），换行拼接。
/// 没有会话就是空串——**不返回空行**，免得调用方以为有一个会话。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsLines(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    write_string(env, &crate::sessions::session_lines().join("\n"))
}

/// 当前是 `SESSION_STATE_LOST`(0) 还是 `SESSION_STATE_PRESENT`(1)。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsLiveness(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JInt {
    JInt::from(crate::session_liveness())
}

/// **手动**结束全部会话（「一键清理」），返回清掉了几个。
///
/// 这是「会话数量不上限」配的唯一出口：不自动淘汰，但用户想清就能清。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsKillAll(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JInt {
    crate::sessions::kill_all() as JInt
}

/// 结束全部 **root / Shizuku** 会话，返回清掉了几个。
///
/// 给「特权会话不保活」那个开关用：见 [`crate::sessions::should_keep`]。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsKillPrivileged(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JInt {
    crate::sessions::kill_privileged() as JInt
}

/// 一条链路断了。按开关决定要不要顺手清掉特权会话。
///
/// 蓝牙那边在 `handleConnection` 的 finally 里调（那里**确实**知道
/// 对端走了）；WiFi 那两条没有对应的 Kotlin 回调。
///
/// **新建的**特权会话由 core 在建表之前就拦住（`ServerConfig::no_keepalive_privileged`），
/// 三条通道都精确生效；这个入口管的是**开关打开之前**就已在表里的那些。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSessionsLinkClosed(
    env: JNIEnvPtr,
    _class: JClass,
    peer: JString,
) -> JInt {
    let peer = read_string(env, peer);
    match crate::sessions::on_link_closed(peer.trim()) {
        // 没开「特权不保活」：不动手，用 -1 和「清了 0 个」区分开
        // —— 后者是「开了开关但本来就没有特权会话」。
        None => -1,
        Some(n) => n as JInt,
    }
}

/// 配置并启动一次服务端会话。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerStart(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    token: JString,
    as_root: u8,
    su_path: JString,
    mode: JInt,
    cwd: JString,
    use_shizuku: u8,
    rish_path: JString,
) -> JInt {
    let token = read_string(env, token);
    let su_path = read_string(env, su_path);
    let cwd = read_string(env, cwd);
    let rish_path = read_string(env, rish_path);

    let Some(s) = server_mut(handle) else {
        throw(env, "java/lang/IllegalStateException", "nativeServerStart: bad handle");
        return -1;
    };

    let settings = ServerSettings {
        token: Some(token),
        as_root: as_root != 0,
        su_path: if su_path.trim().is_empty() {
            None
        } else {
            Some(su_path.trim().to_string())
        },
        use_shizuku: use_shizuku != 0,
        // 终端通道端口由 nativeWifiTerminalStart 单独启动，这里不用带。
        wifi_terminal_port: 0,
        rish_path: if rish_path.trim().is_empty() {
            None
        } else {
            Some(rish_path.trim().to_string())
        },
        mode: mode_from_int(mode),
        cwd: if cwd.trim().is_empty() {
            ServerSettings::default().cwd
        } else {
            PathBuf::from(cwd.trim())
        },
        log_file: s.settings().log_file,
        // 会话目录/ring 由 nativeServerSetSessions 单独设，这里原样带过去
        // ——不带走的话 nativeServerStart 会把刚设好的又冲成默认值。
        session_dir: s.settings().session_dir,
        session_ring_bytes: s.settings().session_ring_bytes,
    };

    if let Err(e) = s.set_settings(settings) {
        throw(env, "java/lang/IllegalStateException", &e);
        return -1;
    }
    match s.start() {
        Ok(()) => 0,
        Err(e) => {
            throw(env, "java/lang/IllegalStateException", &e);
            -1
        }
    }
}

/// 把蓝牙收到的字节喂给会话，返回吃进去的字节数。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerFeed(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    data: JByteArray,
) -> JInt {
    let bytes = read_bytes(env, data);
    with_server!(env, handle, "nativeServerFeed", |s| s.feed(&bytes) as JInt)
}

/// 告诉会话对端断开了。`serve()` 读到 EOF 后会杀掉子进程并收尾。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerFeedEof(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    with_server!(env, handle, "nativeServerFeedEof", |s| {
        s.feed_eof();
    });
}

/// 取走要写回蓝牙的字节。永不阻塞，没数据就是空数组。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerTakeOut(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JByteArray {
    match server(handle) {
        Some(s) => {
            let mut out = Vec::new();
            s.take_out(&mut out);
            write_bytes(env, &out)
        }
        None => write_bytes(env, &[]),
    }
}

/// 还有多少字节等着写回去。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerOutLen(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_server!(env, handle, "nativeServerOutLen", |s| s.out_len() as JInt)
}

/// 0 = 未开始，1 = 运行中，2 = 已结束。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerStatus(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_server!(env, handle, "nativeServerStatus", |s| s.status() as JInt)
}

/// 会话统计，三段用 `\u{1}` 分隔：命令数、拒绝数、发出字节数。还没结束就是空串。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerStats(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JString {
    let payload = match server(handle).and_then(|s| s.stats()) {
        // 第 4 个字段是「有没有通过鉴权」：会话结束时界面靠它区分
        // 「token 不对」和「客户端正常断开」——不然只会打一句笼统的
        // 「会话结束」，用户根本看不出是 token 填错了。
        Some(stats) => format!(
            "{}\u{1}{}\u{1}{}\u{1}{}",
            stats.commands,
            stats.denied,
            stats.bytes_out,
            if stats.authenticated { 1 } else { 0 }
        ),
        None => String::new(),
    };
    write_string(env, &payload)
}

// ---------------------------------------------------------------------------
// WiFi 通道
// ---------------------------------------------------------------------------

/// 在 `port` 上开 WiFi 监听（0 = 让系统挑）。返回**实际**端口；失败返回 0。
///
/// 参数和 `nativeServerStart` 一样：WiFi 会话同样要 token / root / 模式 /
/// 工作目录，只是它不绑定蓝牙那条连接，可以长期开着、同时接很多条。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiStart(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    token: JString,
    as_root: u8,
    su_path: JString,
    mode: JInt,
    cwd: JString,
    port: JInt,
    use_shizuku: u8,
    rish_path: JString,
) -> JInt {
    let token = read_string(env, token);
    let su_path = read_string(env, su_path);
    let cwd = read_string(env, cwd);
    let rish_path = read_string(env, rish_path);

    let Some(s) = server(handle) else {
        throw(env, "java/lang/IllegalStateException", "nativeWifiStart: bad handle");
        return 0;
    };

    let settings = ServerSettings {
        token: Some(token),
        as_root: as_root != 0,
        su_path: if su_path.trim().is_empty() {
            None
        } else {
            Some(su_path.trim().to_string())
        },
        use_shizuku: use_shizuku != 0,
        // 终端通道端口由 nativeWifiTerminalStart 单独启动，这里不用带。
        wifi_terminal_port: 0,
        rish_path: if rish_path.trim().is_empty() {
            None
        } else {
            Some(rish_path.trim().to_string())
        },
        mode: mode_from_int(mode),
        cwd: if cwd.trim().is_empty() {
            ServerSettings::default().cwd
        } else {
            PathBuf::from(cwd.trim())
        },
        log_file: s.settings().log_file,
        session_dir: s.settings().session_dir,
        session_ring_bytes: s.settings().session_ring_bytes,
    };
    if let Err(e) = s.set_settings(settings) {
        log_error(&e);
        return 0;
    }

    let p = if port <= 0 { 0u16 } else { port as u16 };
    match s.start_wifi(p) {
        Ok(actual) => actual as JInt,
        Err(e) => {
            log_error(&e);
            0
        }
    }
}

/// 停掉 WiFi 监听。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiStop(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    if let Some(s) = server(handle) {
        s.stop_wifi();
    }
}

/// 当前 WiFi 端口（0 = 没在跑）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiPort(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_server!(env, handle, "nativeWifiPort", |s| s.wifi_port() as JInt)
}

/// 当前活着的 WiFi 连接数。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiConnections(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_server!(env, handle, "nativeWifiConnections", |s| s
        .wifi_connections() as JInt)
}

/// 主动结束会话（服务停止、或蓝牙断开时调）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerClose(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    with_server!(env, handle, "nativeServerClose", |s| {
        s.close();
    });
}

/// 服务端版本号，显示在界面上。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeServerVersion(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    write_string(env, env!("CARGO_PKG_VERSION"))
}

/// 由 Kotlin 塞进来本机地址和两个 WiFi 端口。
///
/// Rust 标准库没有网卡枚举，只能让 Kotlin 算好。握手时随 `NetInfo`
/// 报给客户端——用户连上蓝牙就自动拿到 WiFi 地址，不用手抄。
///
/// 两个端口：`port` 是**文件传输**通道，`terminal_port` 是**终端**通道。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSetNet(
    env: JNIEnvPtr,
    _class: JClass,
    addrs_csv: JString,
    port: JInt,
    terminal_port: JInt,
) {
    let csv = read_string(env, addrs_csv);
    crate::set_net_addrs(&csv);
    crate::set_net_port(port.clamp(0, 65535) as u16);
    crate::set_net_terminal_port(terminal_port.clamp(0, 65535) as u16);
}

/// 由 Kotlin 塞进来本机蓝牙名和地址。
///
/// 名字要 `BLUETOOTH_CONNECT`、地址要系统设置权限或 root，Rust 这边都读不到，
/// 只能让 Kotlin 探好塞进来。握手时随 `NetInfo` 报给客户端。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeSetDeviceIdentity(
    env: JNIEnvPtr,
    _class: JClass,
    name: JString,
    address: JString,
) {
    let name = read_string(env, name);
    let address = read_string(env, address);
    crate::set_device_identity(&name, &address);
}

/// 在 `port` 上开 WiFi **终端**监听（0 = 让系统挑）。返回实际端口，负数表示失败。
///
/// 和文件传输是两个独立的监听器：传大文件时会同时开几十条连接，都挤在一个
/// accept 队列里的话，终端敲一个字符要等它们让路。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiTerminalStart(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    port: JInt,
) -> JInt {
    let Some(s) = server(handle) else {
        throw(
            env,
            "java/lang/IllegalStateException",
            "nativeWifiTerminalStart: bad handle",
        );
        return -1;
    };
    match s.start_wifi_terminal(port.clamp(0, 65535) as u16) {
        Ok(actual) => actual as JInt,
        Err(e) => {
            throw(env, "java/lang/IllegalStateException", &e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiTerminalStop(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    if let Some(s) = server(handle) {
        s.stop_wifi_terminal();
    }
}

/// 当前终端通道端口，0 = 没开。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_server_BshNative_nativeWifiTerminalPort(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    server(handle)
        .and_then(|s| s.wifi_terminal_port())
        .unwrap_or(0) as JInt
}
