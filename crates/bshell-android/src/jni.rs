//! Hand written JNI bridge for the Android **client**.
//!
//! The plumbing (primitive types, function-table access, string and byte-array
//! marshalling, the oracle-verified slot indices) lives in `bshell-jni` and is
//! shared with the Android execution end. This module only defines the
//! `com.bshell.sender.BshNative` surface.

use bshell_jni::{
    read_bytes, read_string, throw, write_bytes, write_string, JByteArray, JClass, JInt, JLong,
    JString, JNIEnvPtr,
};

use crate::engine::Engine;
use bshell_core::transfer::{TransferState, MAX_THREADS};
use crate::EngineHandle;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// Borrow the engine behind a handle, or `None` when the handle is dead.
unsafe fn engine<'a>(handle: JLong) -> Option<&'a mut Engine> {
    if handle == 0 {
        None
    } else {
        Some(&mut *(handle as usize as EngineHandle))
    }
}

macro_rules! with_engine {
    ($env:expr, $handle:expr, $name:expr, |$engine:ident| $body:expr) => {{
        match unsafe { engine($handle) } {
            Some($engine) => $body,
            None => {
                unsafe { throw($env, "java/lang/IllegalStateException", concat!($name, ": the engine handle is not valid")) };
                Default::default()
            }
        }
    }};
}

// ---------------------------------------------------------------------------
// exported native methods (Kotlin object com.bshell.sender.BshNative)
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeNew(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JLong {
    crate::bsh_engine_new() as usize as JLong
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFree(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) {
    if handle != 0 {
        crate::bsh_engine_free(handle as usize as EngineHandle);
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeHello(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    token: JString,
    mode: JInt,
    elevate: JInt,
    // 客户端终端的列数 / 行数。**必须握手时给**：服务端握完手立刻建
    // PTY，之后再发 RESIZE 就晚了（PTY 会按默认 80x24 建，两端行宽
    // 不一致 → 长输出错位）。0 表示没说，服务端用自己的配置。
    cols: JInt,
    rows: JInt,
) -> JInt {
    let token = read_string(env, token);
    with_engine!(env, handle, "nativeHello", |e| {
        let mode = bshell_proto::SessionMode::from_u8(mode as u8)
            .unwrap_or(bshell_proto::SessionMode::Exec);
        // 身份由客户端点名：0 普通 / 1 root / 2 Shizuku。不认识的值当普通，
        // 跟协议那边的宽容策略保持一致。
        let elevate = bshell_proto::Elevate::from_u8(elevate.max(0).min(255) as u8)
            .unwrap_or_default();
        e.hello_sized(
            &token,
            "bshell-android",
            mode,
            elevate,
            cols.max(0).min(u16::MAX as i32) as u16,
            rows.max(0).min(u16::MAX as i32) as u16,
        ) as JInt
    })
}

/// 会话中途切换执行身份。服务端会重启常驻解释器（exec 模式则是下一条命令生效）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSetElevate(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    elevate: JInt,
) -> JInt {
    with_engine!(env, handle, "nativeSetElevate", |e| {
        let elevate =
            bshell_proto::Elevate::from_u8(elevate.max(0).min(255) as u8).unwrap_or_default();
        e.set_elevate(elevate) as JInt
    })
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeExec(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    cmd: JString,
    timeout_ms: JInt,
) -> JInt {
    let cmd = read_string(env, cmd);
    // A negative timeout means "never time this command out"; the wire protocol
    // expresses that with the TIMEOUT_NONE sentinel.
    let timeout = if timeout_ms < 0 {
        bshell_proto::TIMEOUT_NONE
    } else {
        timeout_ms as u32
    };
    with_engine!(env, handle, "nativeExec", |e| e.exec(&cmd, timeout) as JInt)
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeCancel(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JInt,
) {
    with_engine!(env, handle, "nativeCancel", |e| {
        e.cancel(id as u32);
    });
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativePing(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_engine!(env, handle, "nativePing", |e| e.ping() as JInt)
}

/// 把原始字节写进远端命令的标准输入。
///
/// 终端模式下每个按键都走这里（`Message::Stdin`），而不是攒成一行再 `Exec`——
/// `vim`、`top` 这类程序要的就是「按一个键立刻到」。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeStdin(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JInt,
    data: JByteArray,
) -> JInt {
    let bytes = read_bytes(env, data);
    with_engine!(env, handle, "nativeStdin", |e| {
        e.send_stdin(id as u32, &bytes) as JInt
    })
}

/// 上报终端窗口大小，服务端会把它转成 `TIOCSWINSZ`。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeResize(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JInt,
    cols: JInt,
    rows: JInt,
) -> JInt {
    with_engine!(env, handle, "nativeResize", |e| {
        e.resize(
            id as u32,
            cols.clamp(1, u16::MAX as JInt) as u16,
            rows.clamp(1, u16::MAX as JInt) as u16,
        ) as JInt
    })
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeBye(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    reason: JString,
) {
    let reason = read_string(env, reason);
    with_engine!(env, handle, "nativeBye", |e| {
        e.bye(&reason);
    });
}

// ---------------------------------------------------------------------------
// 会话保活 / 重连续接（协议 v2）
//
// 这几条和 `nativeSetElevate` / `nativeResize` 是**同一类**：只把消息排进
// 引擎的发送队列就返回，结果异步地从 `nativePoll` 的事件里回来
// （蓝牙这条路上没有同步往返）。
//
// 返回值约定：
//   0  = 已经排进发送队列（**不代表对端收到了**）
//   -1 = 一条都没排进去：句柄无效（`with_engine!` 抛
//        IllegalStateException 之后返回 0 的占位值会被这条覆盖），
//        或者**没握手成功 / 这台执行端不支持保活**。
//
// 为什么「没握手就不发」这一条必须是硬规则：v1 执行端的解码器是白名单，
// 收到未知 kind 会**直接断开连接**——用户看到的是「一连上就掉线」。
// 引擎自己在 `keep_alive_available()` 里也判了一次，这里是第二道闸。
//
// 调用方（`ShellLink`）拿到 0 之后**必须自己触发一次 flushPending**：
// 引擎只负责排队，真正写 socket 的是它那个写入线程，而读循环这时候
// 正阻塞在 `read()` 上，指望不上（`requestFileList` 的注释里踩过这个坑）。
// ---------------------------------------------------------------------------

/// 枚举执行端**还活着**的会话。结果是一条 `SESSION_INFO` 事件。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionList(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_engine!(env, handle, "nativeSessionList", |e| {
        if e.keep_alive_available() {
            e.session_list();
            0 as JInt
        } else {
            -1 as JInt
        }
    })
}

/// 附回一个会话，并从 `from_seq` 起补齐断线期间的输出。
///
/// **`from_seq` 是「已经显示到哪」的下一个字节序号**（第一次附传 0），
/// 不是「要跳过多少字节」。执行端会先回一条 `SESSION_OK`（带**对齐后**的
/// `next_seq`），再回若干 `SESSION_REPLAY`，然后转入实时转发。
///
/// ⚠️ **令牌不从这里传**：`HELLO_OK` 里拿到的那个附身令牌留在引擎内部，
/// Kotlin 侧看不到、也不该看到（拿到它的人可以接管这个会话，root 会话也一样）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionAttach(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JString,
    from_seq: JLong,
) -> JInt {
    let id = read_string(env, id);
    with_engine!(env, handle, "nativeSessionAttach", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        // 序号是 u64；负数在协议里没有意义（客户端从 0 开始记），夹到 0。
        let from_seq = from_seq.max(0) as u64;
        e.session_attach(&id, from_seq);
        0 as JInt
    })
}

/// 从会话上**脱附**（会话继续跑：解释器、前台作业、输出落盘都不受影响）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionDetach(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JString,
) -> JInt {
    let id = read_string(env, id);
    with_engine!(env, handle, "nativeSessionDetach", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        e.session_detach(&id);
        0 as JInt
    })
}

/// **真的**结束一个会话（解释器体面退出，不行再杀进程树）；日志保留。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionKill(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JString,
) -> JInt {
    let id = read_string(env, id);
    with_engine!(env, handle, "nativeSessionKill", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        e.session_kill(&id);
        0 as JInt
    })
}

/// 清掉一个会话的**磁盘日志**（内存 ring 不动，会话也不受影响）。
///
/// ⚠️ 这个符号**不在最初约定的四个里**：是接 `SessionApi.clearLog(id)` 时
/// 补的第五个。引擎早就有 `session_clear_log`，缺的只是这一层转接；
/// 不补的话 `clearLog` 只能永远返回 false，界面会退回「0 字节上传截断」
/// 那条歪路（文件通道语义不对，还可能把别人正在传的文件当日志截了）。
///
/// 语义：执行端把 `<session_dir>/sessions/<id>.log` 截断为 0，并把
/// `log_start_seq` 抬到**当前总序号**——那之前的字节从此只能靠 ring 回放。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionClearLog(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JString,
) -> JInt {
    let id = read_string(env, id);
    with_engine!(env, handle, "nativeSessionClearLog", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        e.session_clear_log(&id);
        0 as JInt
    })
}

/// **主动新建**一条保活会话（用户要的「多任务并行」）。
///
/// 语义和上面那几个 `nativeSession*` 一致：返回 `0` 表示已经排队发出去，
/// `-1` 表示现在不能发（没握手 / 执行端不支持保活）。
///
/// 成功之后服务端回**两条**，两条都走已有的 `KIND_SESSION_INFO`（13）通路，
/// **不新增事件类型**：
/// 1. `SESSION_OK`：`code = 0`（`attached = false`，新会话是未附着的），
///    payload 是 `id \t next_seq \t 0`。新会话**自己的**附身令牌留在引擎里
///    （`SESSION_OK.attach_token`），Kotlin 拿不到、也不该拿到。
/// 2. `SESSION_INFO`：一行元数据，`code = 1`。第 14 个字段
///    `own = 0`——`own` 的语义是「发起本次请求那条连接的自动会话」，
///    新建出来的**不是**，客户端照旧用 `attached` 判断它在不在用。
///    （现在这一行是 **15** 个字段，最后那个是名称，见 `encode_session_info`。）
///
/// `cols` / `rows` 传 0 = 用执行端的配置；`elevate` 用 `Elevate::to_u8` 的编码
/// （0 普通 / 1 root / 2 shizuku），拿不到该身份时服务端回 `ERROR`（`Denied`），
/// 不会悄悄建成普通身份。
///
/// ★ 2026-10-07（用户要求：凭据可选、创建时选）★ `open`：
/// 非 0 ⇒ 请求执行端建一条**不要凭据**的会话 ✓ 任何设备都能附 ✓
/// （多设备共用一条会话 ✓ 用户的原话：「多会话不应该需要凭据才能连接，
/// 否则无法在多设备使用同一个会话」✓）。
/// 执行端到底照办没有，由它回的 `SESSION_OK.open` 告诉 Kotlin 侧 ✓
/// 老执行端不认识这个字节 ⇒ 建的会话一律要凭据 ✓ 客户端照旧存令牌 ✓。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionNew(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    cols: JInt,
    rows: JInt,
    elevate: JInt,
    open: JInt,
) -> JInt {
    with_engine!(env, handle, "nativeSessionNew", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        // 尺寸 / 身份都是「小整数」：负数在协议里没有意义，夹到合法范围，
        // 免得把一个负数当成 u16 的巨大值发出去（那会建出一条 65535 列的终端）。
        let cols = cols.clamp(0, u16::MAX as i32) as u16;
        let rows = rows.clamp(0, u16::MAX as i32) as u16;
        let elevate = bshell_proto::Elevate::from_u8(elevate.clamp(0, u8::MAX as i32) as u8)
            .unwrap_or_default();
        // ★ 2026-10-07（凭据可选）：`open != 0` = 这条会话不要凭据 ✓
        //   非 0 一律当"要开放"（Kotlin 侧传 1/0 ✓ 这里不挑具体值 ✓
        //   免得将来 Kotlin 传了 2 就变成"不要" ✗ 那是最糟的失败方向 ✓）。
        e.session_new(cols, rows, elevate, open != 0);
        0 as JInt
    })
}

/// 最近一次按会话取令牌的**诊断摘要**（给共享侧打一行日志用）。
///
/// 返回一行现成文本，例如：
///
/// ```text
/// sessionRename id=2ad2aec6 token_sha=3f1a9c2b from=handshake
/// ```
///
/// ## 为什么必须由引擎给
///
/// 令牌**不进 Kotlin**（`attach_token` 与 `session_tokens` 都只留在引擎里），
/// 所以共享侧既算不出指纹、更不知道用的是哪一路。而这两样正是排查
/// 「客户端说他发的是 X、执行端说收到的不是 X」的关键：
///
/// * 两侧 `token_sha` **相同**而服务端仍拒绝 ⇒ 令牌其实一致，问题在服务端；
/// * **不同** + `from=session-table` ⇒ 命中了表里那条（可能是上次连接的过期值）；
/// * **不同** + `from=handshake` ⇒ 本次连接那个令牌本身不对。
///
/// `from` 的取值：`session-table` / `handshake` / `none`（两边都没有）。
/// 还没做过任何按会话操作时返回**空串**。
///
/// ⚠️ 返回的文本里**没有任何令牌内容**，只有不可反推的 8 个十六进制字符、
/// 一个操作名、一个短 id 与来源枚举。共享侧拿到直接 `Log.i` 即可。
/// 五个按会话操作（attach / detach / kill / clearLog / rename）都会更新它。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeLastTokenUse(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JString {
    let text = match engine(handle) {
        Some(e) => e.last_token_use_line(),
        None => String::new(),
    };
    write_string(env, &text)
}

/// 把一个 **hex** 令牌转成**指纹**（SHA-256 前 8 个 hex 字符），给诊断日志用。
///
/// ## 为什么要有它（2026-10-06 真机缺陷排查）
///
/// 真机现场是「客户端说他发的是 X、执行端说收到的不是 X」，而两边都**不许**
/// 把令牌打出来（那是凭据）。`bshell-core` 的 `token_fingerprint` 是**唯一**
/// 允许出现在日志里的令牌派生值；这个 JNI 把它开给共享侧，好让客户端那行
/// 日志能打**同一算法、同一截断**的标记：
///
/// ```text
/// 客户端：BSH_SESSION sessionRename rc=0 id=2ad2aec6… token_sha=3f1a9c2b from=session-table
/// 服务端：session 2ad2aec6… rejected a bad attach token (32 byte(s) presented, sha=8d02ee41;
///         the session wants sha=3f1a9c2b, handshake #7, this connection is handshake #7)
/// ```
///
/// 两个 sha 一比就能定责：**相同** ⇒ 令牌其实一致（问题在服务端的比较或会话侧
/// 的令牌来源）；**不同** ⇒ 客户端交出去的就是另一个值。
///
/// ## 入参与返回
///
/// * 入参是令牌的 **hex**（64 个十六进制字符 = 32 字节，大小写都收）；
/// * 返回 8 个十六进制字符；入参不是 32 字节合法 hex（含空串）时返回**空串**
///   ——调用方据此知道「没有令牌可打」，**不要**把空串当成一个指纹。
///
/// ⚠️ **纪律**：这是唯一允许外流的令牌派生值。调用方**不许**把入参（令牌的
/// hex 本身）写进日志、事件或界面——它不是「编码过所以安全」，它就是凭据。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeTokenFingerprint(
    env: JNIEnvPtr,
    _class: JClass,
    token_hex: JString,
) -> JString {
    let text = read_string(env, token_hex);
    let trimmed = text.trim();
    // 长度先卡死：不是 32 字节的 hex 就一个字都不喂进哈希。
    if trimmed.len() != bshell_proto::ATTACH_TOKEN_LEN * 2 {
        return write_string(env, "");
    }
    let mut bytes = Vec::with_capacity(bshell_proto::ATTACH_TOKEN_LEN);
    let raw = trimmed.as_bytes();
    let mut i = 0;
    while i + 1 < raw.len() {
        let (Some(hi), Some(lo)) = (hex_val(raw[i]), hex_val(raw[i + 1])) else {
            return write_string(env, "");
        };
        bytes.push((hi << 4) | lo);
        i += 2;
    }
    write_string(env, &bshell_core::registry::token_fingerprint(&bytes))
}

/// 十六进制字符 → 数值（大小写都收）。
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// **给会话取个名字**（空串 = 清除名称）。
///
/// 语义和上面那几个 `nativeSession*` 一致：返回 `0` = 已排队，`-1` = 现在不能发
/// （没握手 / 执行端不支持保活）。
///
/// 应答是一条 `SESSION_INFO`（**改名之后**那条会话，含新名称），走**已有的**
/// `EventKind::SessionInfo`（13）通路，**不新增事件类型**；客户端据此刷新列表。
/// 名称就在那一行的**最后一个字段**（第 15 个）里。
///
/// ⚠️ 名称的清洗（去首尾空白、去控制字符含 TAB/换行、按字符数截到 24）由
/// **执行端**做：它才是唯一知道「这一行怎么被拆」的一方，而且这样两端不会各
/// 截一次、结果不一致。这里**原样转发**用户输入（只做长度上的粗保护，
/// 免得把一整屏文本塞进一帧）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionRename(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    id: JString,
    name: JString,
) -> JInt {
    let id = read_string(env, id);
    let name = read_string(env, name);
    with_engine!(env, handle, "nativeSessionRename", |e| {
        if !e.keep_alive_available() {
            return -1 as JInt;
        }
        e.session_rename(&id, &name);
        0 as JInt
    })
}

// ---------------------------------------------------------------------------
// 附身令牌的导出 / 导入
//
// ## 为什么必须跨界（这是「App 被杀掉还能接回原会话」的唯一前提）
//
// 令牌只在 **握手那一次** 经已鉴权的信道下来。客户端进程被系统杀掉之后，
// 引擎（连同它内存里那份令牌）一起没了，而执行端那边的会话还活着。
// 没有持久化的令牌，重连时**附不回去**（`ATTACH` 校验不过，服务端回
// `Unauthorized`），用户看到的就是「我的会话丢了」。
//
// 所以这两个方法存在的意义就是把令牌交给 Kotlin 落盘
// （SharedPreferences 的 `saveAttachToken` / `loadAttachToken`）。
//
// ## 纪律（**必须守住**）
//
// * 令牌**只在这两个方法里出现**：不进事件批次、不进任何日志、不进界面文案。
//   调用方也别把它打出来。
// * 导出用**空串**表示「这台执行端还没给过令牌（或还没握手）」，
//   **不抛异常**——那是一个正常状态，不是错误。
// * 导入失败返回 -1（长度不对 / 不是 hex / 句柄无效）。**绝不「尽量解析」**：
//   一个被截断的令牌必须报错，不能悄悄变成别的东西
//   （core 的 `attach_token_from_hex` 同一条原则）。
// ---------------------------------------------------------------------------

/// 导出当前附身令牌的 **hex** 形式（给 Kotlin 持久化）。
///
/// 没有令牌（还没握手，或这台执行端 version < 2 / 没给令牌）返回**空串**。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionExportToken(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JString {
    let text = match engine(handle) {
        Some(e) => e.attach_token_hex(),
        None => String::new(),
    };
    write_string(env, &text)
}

/// 把持久化过的令牌写回引擎（下次 `SESSION_ATTACH` / `DETACH` / `KILL` 用它）。
///
/// **只有一处用得上**：客户端自己重启、但执行端那边的会话还活着。
/// 正常握手路径下令牌由 `HELLO_OK` 自动带上，不需要调它。
///
/// 返回 0 = 已接受；-1 = 长度不是 32 字节 / 不是合法 hex / 句柄无效。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionImportToken(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    token: JString,
) -> JInt {
    let text = read_string(env, token);
    // ⚠️ 这里**不能**用 `with_engine!`：它的失败分支返回 `Default::default()`
    // （也就是 0），那在别的方法里只是「没排进队列」，在这里会被读成
    // **导入成功** ✗。句柄无效必须如实报 -1。
    let Some(e) = engine(handle) else {
        return -1 as JInt;
    };
    // 读失败给的是空串，长度校验必然拒绝它。
    i32::from(!e.set_attach_token_hex(&text)) as JInt
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFeed(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    data: JByteArray,
) -> JInt {
    let bytes = read_bytes(env, data);
    with_engine!(env, handle, "nativeFeed", |e| e.feed(&bytes) as JInt)
}

// ---------------------------------------------------------------------------
// 「会话 id → 它的附身令牌」这张表的导出 / 导入（2026-10-06 追加）
//
// ## 为什么单个令牌那套不够了
//
// `nativeSessionExportToken` / `nativeSessionImportToken` 管的是**连接那一个**
// 令牌：自动会话用的就是它，所以「杀掉 App 再回来」一直够用。
// 但 `SESSION_NEW` 建出来的会话有**它自己**的令牌（服务端在
// `SESSION_OK.attach_token` 里交回来），这份令牌只在引擎内存里 ——
// 客户端一断线，新建的会话就再也附不回去了。
//
// 所以这里把「一张表」也开出来：客户端把它和单个令牌一起存进 prefs 就行。
// 格式**与客户端 prefs 里已有的那份完全一致**（`id:hex` 每行一条），
// 所以那边不需要转换。
//
// ## 纪律（同上面那两条）
//
// * 表里全是**凭据**：只进私有存储，**不进事件批次、不进日志、不进界面**。
// * 导出**永远成功**（没有条目就是空串，那是正常状态）。
// * 导入是**合并**（同 id 覆盖），**绝不清空**：握手时引擎里已经装了本次连接的
//   令牌，清空就等于把它冲掉。返回收下的条数；句柄无效返回 -1。
// ---------------------------------------------------------------------------

/// 导出「会话 id → 令牌」整张表，给 Kotlin 持久化。
///
/// 返回每行 `id:hex`、行间换行、末尾不带换行；表空时返回**空串**（不是错误）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionTokenTableExport(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JString {
    let text = match engine(handle) {
        Some(e) => e.session_token_table_export(),
        None => String::new(),
    };
    write_string(env, &text)
}

/// 把 Kotlin 存下来的整张表**合并**进引擎（同 id 覆盖，不清空已有的）。
///
/// 返回收下的条数（`>= 0`）；`-1` = 句柄无效。格式不对的行会被跳过，
/// **不因为一行坏数据把整张表丢了**。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeSessionTokenTableImport(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    table: JString,
) -> JInt {
    let text = read_string(env, table);
    // 同 `nativeSessionImportToken`：这一步不能用 `with_engine!`，它的失败分支
    // 返回 0，会被读成「导入成功但一条都没收」。
    let Some(e) = engine(handle) else {
        return -1 as JInt;
    };
    e.session_token_table_import(&text) as JInt
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeTakeOut(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JByteArray {
    match engine(handle) {
        Some(e) => {
            let bytes = e.take_outbox();
            write_bytes(env, &bytes)
        }
        None => write_bytes(env, &[]),
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativePoll(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JByteArray {
    match engine(handle) {
        Some(e) => {
            let blob = e.encode_pending_events();
            e.clear_events();
            write_bytes(env, &blob)
        }
        None => write_bytes(env, &[]),
    }
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFatal(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_engine!(env, handle, "nativeFatal", |e| i32::from(e.fatal.is_some()))
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFatalMessage(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JString {
    let text = match engine(handle) {
        Some(e) => e.fatal.clone().unwrap_or_default(),
        None => String::new(),
    };
    write_string(env, &text)
}

#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeMode(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_engine!(env, handle, "nativeMode", |e| e.mode.as_u8() as JInt)
}

/// Protocol version, so the UI can show it and refuse obvious mismatches early.
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeProtocolVersion(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JInt {
    bshell_proto::PROTOCOL_VERSION as JInt
}

// ---------------------------------------------------------------------------
// 蓝牙文件上传
//
// 和 WiFi 那套的**根本区别**：蓝牙只有一条链路，而且是 Kotlin 持有的 socket，
// Rust 摸不到。所以这里不能自己开连接、也不该一口气把文件全塞进发送队列——
// 几百 MB 会直接把内存吃爆。
//
// 办法是「泵」：Rust 负责读文件和组帧，但每推一块之前先看发送队列有多满；
// Kotlin 那边只管循环调用 + 把字节抽走写进 socket。
// ---------------------------------------------------------------------------

/// 发送队列高水位。超过就先不推新块，等 Kotlin 把字节抽走。
/// 256 KB 大约是一秒的蓝牙吞吐：够填满链路，又不至于让交互变卡。
const OUTBOX_HIGH_WATER: usize = 256 * 1024;

/// 每次推的数据块大小。蓝牙 MTU 不大，块太大只会让交互变卡。
const BT_CHUNK: usize = 8 * 1024;

struct BtUpload {
    file: std::fs::File,
    total: u64,
    sent: u64,
    /// 文件读完了、FileEnd 也排进去了。
    finished: bool,
}

static BT_UPLOAD: Mutex<Option<BtUpload>> = Mutex::new(None);

/// 上一次文件操作失败的原因。
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn set_last_error(msg: &str) {
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.to_string());
}

/// 开始一次蓝牙上传。返回文件大小，失败返回 -1。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileBeginUpload(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    local_path: JString,
    remote_path: JString,
) -> JLong {
    let local = read_string(env, local_path);
    let remote = read_string(env, remote_path);

    let meta = match std::fs::metadata(&local) {
        Ok(m) => m,
        Err(e) => {
            set_last_error(&format!("读不到 {local}: {e}"));
            return -1;
        }
    };
    let file = match std::fs::File::open(&local) {
        Ok(f) => f,
        Err(e) => {
            set_last_error(&format!("打不开 {local}: {e}"));
            return -1;
        }
    };
    let total = meta.len();

    let Some(engine) = engine(handle) else {
        set_last_error("无效的引擎句柄");
        return -1;
    };
    engine.file_put(&remote, total, 0);
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = None;

    *BT_UPLOAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(BtUpload {
        file,
        total,
        sent: 0,
        finished: false,
    });
    total as JLong
}

/// 推一块（如果发送队列还有空间）。
///
/// 返回 1 = 还没传完、继续调；0 = 全推完了；-1 = 出错。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFilePump(
    _env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    let Some(engine) = engine(handle) else {
        set_last_error("无效的引擎句柄");
        return -1;
    };
    // 队列太满就先让路：Kotlin 那边会把字节抽走写进 socket。
    if engine.outbox_len() > OUTBOX_HIGH_WATER {
        return 1;
    }

    let mut guard = BT_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(up) = guard.as_mut() else {
        return -1;
    };
    if up.finished {
        return 0;
    }

    use std::io::Read;
    let mut buf = vec![0u8; BT_CHUNK];
    match up.file.read(&mut buf) {
        Ok(0) => {
            // 读完了：补一个 FileEnd，服务端才知道该收尾落盘。
            engine.file_end();
            up.finished = true;
            0
        }
        Ok(n) => {
            engine.file_data(&buf[..n]);
            up.sent += n as u64;
            1
        }
        Err(e) => {
            set_last_error(&format!("读文件失败: {e}"));
            -1
        }
    }
}

/// 上传进度：`已发\t总数\t是否结束`。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileProgress(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    let text = {
        let guard = BT_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(u) => format!("{}\t{}\t{}", u.sent, u.total, if u.finished { 1 } else { 0 }),
            None => "0\t0\t0".to_string(),
        }
    };
    write_string(env, &text)
}

/// 清掉上传状态（传完或断开时调）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileReset(
    _env: JNIEnvPtr,
    _class: JClass,
) {
    *BT_UPLOAD.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// 蓝牙上列对端一个目录。结果异步回来，是个 `FILE_LIST_OK` 事件。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileList(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    path: JString,
) -> JInt {
    let path = read_string(env, path);
    with_engine!(env, handle, "nativeFileList", |e| {
        e.file_list(&path);
        0 as JInt
    })
}

/// 蓝牙上下载一个文件。数据以 `FILE_DATA` 事件回来，结束是 `FILE_END`。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileGet(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    path: JString,
    offset: JLong,
    length: JLong,
) -> JInt {
    let path = read_string(env, path);
    with_engine!(env, handle, "nativeFileGet", |e| {
        e.file_get(&path, offset.max(0) as u64, length.max(0) as u64);
        0 as JInt
    })
}

/// 发送队列里还压着多少字节。
///
/// 上传循环用它判断「数据推完了、但 socket 还没写完」那个中间状态——
/// 少了它，用户会以为传完了，其实最后几块还在内存里。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeOutLen(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
) -> JInt {
    with_engine!(env, handle, "nativeOutLen", |e| e.outbox_len() as JInt)
}

/// 上一次文件操作失败的原因。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileLastError(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    let text = LAST_ERROR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    write_string(env, &text)
}

// ---------------------------------------------------------------------------
// WiFi 并行文件传输
//
// 这一块**不经过蓝牙那条会话**：Rust 直接开 TCP，N 条连接 = N 个线程。
// UI 侧只需要「发起」和「轮询进度」两个动作。
// ---------------------------------------------------------------------------

/// 当前正在进行的传输（同一时间只允许一个，UI 上也就一条进度条）。
static TRANSFER: Mutex<Option<Arc<TransferState>>> = Mutex::new(None);

/// 发起一次传输。
///
/// `upload` 为真时把 `local_path` 传到对端叫 `remote_path`；为假时反过来，
/// `local_path` 是本地落盘位置。返回 0 表示已开始，非 0 是启动失败的原因
/// （错误文本通过 [`nativeTransferProgress`] 也能读到）。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeTransferStart(
    env: JNIEnvPtr,
    _class: JClass,
    host: JString,
    port: JInt,
    token: JString,
    local_path: JString,
    remote_path: JString,
    threads: JInt,
    upload: u8,
) -> JInt {
    let host = read_string(env, host);
    let token = read_string(env, token);
    let local_path = read_string(env, local_path);
    let remote_path = read_string(env, remote_path);

    {
        let guard = TRANSFER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.as_ref() {
            if s.running.load(Ordering::Acquire) {
                return -1; // 上一个还没结束
            }
        }
    }

    let state = TransferState::new(0);
    *TRANSFER.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());

    // 传输跑在后台线程：大文件要几秒到几十秒，不能卡住 UI 线程。
    let threads = threads.clamp(1, MAX_THREADS as JInt) as usize;
    let port = port.clamp(0, 65535) as u16;
    let spawn = std::thread::Builder::new()
        .name("bsh-transfer".into())
        .spawn(move || {
            let local = std::path::PathBuf::from(&local_path);
            let result = if upload != 0 {
                bshell_core::transfer::upload(
                    &host,
                    port,
                    &token,
                    &local,
                    &remote_path,
                    threads,
                    &state,
                )
            } else {
                bshell_core::transfer::download(
                    &host,
                    port,
                    &token,
                    &remote_path,
                    &local,
                    threads,
                    &state,
                )
            };
            if let Err(e) = result {
                *state.error.lock().unwrap_or_else(|x| x.into_inner()) = Some(e);
            }
            state.running.store(false, Ordering::Release);
        });

    match spawn {
        Ok(_) => 0,
        Err(e) => {
            let msg = format!("起传输线程失败：{e}");
            let guard = TRANSFER.lock().unwrap_or_else(|x| x.into_inner());
            if let Some(s) = guard.as_ref() {
                *s.error.lock().unwrap_or_else(|x| x.into_inner()) = Some(msg);
                s.running.store(false, Ordering::Release);
            }
            -1
        }
    }
}

/// 读进度：`已传\t总数\t是否在跑\t错误`。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeTransferProgress(
    env: JNIEnvPtr,
    _class: JClass,
) -> JString {
    let text = {
        let guard = TRANSFER.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(s) => s.encode(),
            None => "0\t0\t0\t".to_string(),
        }
    };
    write_string(env, &text)
}

/// WiFi 上列对端一个目录。**阻塞调用**（Kotlin 侧要放到后台线程里）。
///
/// 返回的文本格式和蓝牙那条 `FILE_LIST_OK` 事件**完全一致**，
/// 这样界面只要一套渲染代码。出错时以 `!` 开头。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeWifiList(
    env: JNIEnvPtr,
    _class: JClass,
    host: JString,
    port: JInt,
    token: JString,
    path: JString,
) -> JString {
    let host = read_string(env, host);
    let token = read_string(env, token);
    let path = read_string(env, path);
    let port = port.clamp(0, 65535) as u16;

    let text = match bshell_core::transfer::list(&host, port, &token, &path) {
        Ok((path, entries)) => encode_listing(&path, &entries),
        Err(e) => format!("!{e}"),
    };
    write_string(env, &text)
}

/// 把目录内容编成文本给 Kotlin 解析（蓝牙和 WiFi 共用同一套格式）。
fn encode_listing(path: &str, entries: &[bshell_proto::FileEntry]) -> String {
    let mut out = String::with_capacity(64 + entries.len() * 48);
    out.push_str(path);
    for e in entries {
        out.push('\n');
        out.push(if e.is_dir { 'D' } else { 'F' });
        out.push('\t');
        out.push_str(&e.name);
        out.push('\t');
        out.push_str(&e.size.to_string());
        out.push('\t');
        out.push_str(&e.mtime.to_string());
    }
    out
}
/// 让对端就地复制 / 移动一个文件或目录。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeFileCopy(
    env: JNIEnvPtr,
    _class: JClass,
    handle: JLong,
    from: JString,
    to: JString,
    move_it: u8,
) -> JInt {
    let from = read_string(env, from);
    let to = read_string(env, to);
    with_engine!(env, handle, "nativeFileCopy", |e| {
        e.file_copy(&from, &to, move_it != 0);
        0 as JInt
    })
}
/// WiFi 上让对端就地复制 / 移动。**阻塞**，放后台线程。
/// 返回最终落点路径；出错时以 `!` 开头。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeWifiCopy(
    env: JNIEnvPtr,
    _class: JClass,
    host: JString,
    port: JInt,
    token: JString,
    from: JString,
    to: JString,
    move_it: u8,
) -> JString {
    let host = read_string(env, host);
    let token = read_string(env, token);
    let from = read_string(env, from);
    let to = read_string(env, to);
    let port = port.clamp(0, 65535) as u16;
    let text = match bshell_core::transfer::copy(&host, port, &token, &from, &to, move_it != 0) {
        Ok(path) => path,
        Err(e) => format!("!{e}"),
    };
    write_string(env, &text)
}
/// 取消正在跑的 WiFi 传输。
///
/// 只打标记，不掐连接——worker 会在下一个块边界收手，已写出去的都是完整块。
/// 返回 1 表示确实有一个在跑、标记已打上；0 表示当前没有传输。
#[no_mangle]
pub unsafe extern "system" fn Java_com_bshell_sender_BshNative_nativeTransferCancel(
    _env: JNIEnvPtr,
    _class: JClass,
) -> JInt {
    let guard = TRANSFER.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(s) if s.running.load(Ordering::Acquire) => {
            bshell_core::transfer::cancel(s);
            1 as JInt
        }
        _ => 0 as JInt,
    }
}