//! Rust core of the Android command sender.
//!
//! Two entry points exist for the same logic:
//!
//! * [`engine`] — ordinary safe Rust, unit tested on the host.
//! * the `extern "C"` functions below — a thin, allocation free C ABI that both
//!   the JNI bridge *and* the host integration tests call, so the exact code
//!   path that runs on the phone is the one that gets tested.
//!
//! The Bluetooth socket itself is owned by Kotlin (`BluetoothSocket`), because
//! Android has no native RFCOMM API reachable from Rust. Kotlin reads bytes from
//! the socket, hands them to `bsh_engine_feed`, and writes back whatever
//! `bsh_engine_take_out` returns.

pub mod engine;

pub use engine::{Engine, Event, EventKind};

/// 并行文件传输在 `bshell-core` 里（它只依赖 std 和协议，和平台无关），
/// 这里只是重新导出，安卓侧用起来路径更短。
pub use bshell_core::transfer::{split_ranges, TransferState, MAX_THREADS};

/// JNI function table indices, verified against the real `jni.h` by the oracle
/// in `.tools/jni-oracle/`.
///
/// The table itself lives in `bshell-jni` now, because the Android execution end
/// needs exactly the same slots. Re-exported here so the existing host test
/// suite keeps working unchanged.
pub use bshell_jni::jni_abi;

/// The JNI bridge.
///
/// Built for Android and, deliberately, for the host as well: the function table
/// indices are the same on every platform, so `tools/jni-host-test` loads this
/// very code into a desktop JVM and calls every native method. That is the only
/// way to prove the hand written vtable without a phone.
pub mod jni;

use std::os::raw::c_char;

/// Opaque handle used by the C ABI.
pub type EngineHandle = *mut Engine;

unsafe fn as_engine<'a>(handle: EngineHandle) -> Option<&'a mut Engine> {
    if handle.is_null() {
        None
    } else {
        Some(&mut *handle)
    }
}

unsafe fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

/// Create an engine. Returns null only if allocation fails.
#[no_mangle]
pub extern "C" fn bsh_engine_new() -> EngineHandle {
    Box::into_raw(Box::new(Engine::new()))
}

/// Destroy an engine. Passing null is a no-op.
///
/// # Safety
/// `handle` must come from [`bsh_engine_new`] and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_free(handle: EngineHandle) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

/// Queue the opening handshake. `mode` is 0 for exec, 1 for shell.
///
/// # Safety
/// `handle` must be a live engine, `token`/`client` NUL terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_hello(
    handle: EngineHandle,
    token: *const c_char,
    client: *const c_char,
    mode: u8,
) -> u32 {
    let Some(engine) = as_engine(handle) else {
        return 0;
    };
    let mode = bshell_proto::SessionMode::from_u8(mode).unwrap_or(bshell_proto::SessionMode::Exec);
    engine.hello(&cstr(token), &cstr(client), mode)
}

/// Queue a command line; returns the id its output will be tagged with.
///
/// # Safety
/// `handle` must be a live engine, `cmd` a NUL terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_exec(
    handle: EngineHandle,
    cmd: *const c_char,
    timeout_ms: u32,
) -> u32 {
    match as_engine(handle) {
        Some(engine) => engine.exec(&cstr(cmd), timeout_ms),
        None => 0,
    }
}

/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_cancel(handle: EngineHandle, id: u32) -> u32 {
    match as_engine(handle) {
        Some(engine) => engine.cancel(id),
        None => 0,
    }
}

/// # Safety
/// `handle` must be a live engine and `data` must point to `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_stdin(
    handle: EngineHandle,
    id: u32,
    data: *const u8,
    len: usize,
) -> u32 {
    let Some(engine) = as_engine(handle) else {
        return 0;
    };
    let slice = if data.is_null() || len == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(data, len)
    };
    engine.send_stdin(id, slice)
}

/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_stdin_eof(handle: EngineHandle, id: u32) -> u32 {
    match as_engine(handle) {
        Some(engine) => engine.stdin_eof(id),
        None => 0,
    }
}

/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_ping(handle: EngineHandle) -> u32 {
    match as_engine(handle) {
        Some(engine) => engine.ping(),
        None => 0,
    }
}

/// # Safety
/// `handle` must be a live engine, `reason` a NUL terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_bye(handle: EngineHandle, reason: *const c_char) -> u32 {
    match as_engine(handle) {
        Some(engine) => engine.bye(&cstr(reason)),
        None => 0,
    }
}

/// Feed socket bytes. Returns the number of complete frames decoded, or -1 for
/// a null handle.
///
/// # Safety
/// `handle` must be a live engine and `data` must point to `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_feed(
    handle: EngineHandle,
    data: *const u8,
    len: usize,
) -> i32 {
    let Some(engine) = as_engine(handle) else {
        return -1;
    };
    if data.is_null() || len == 0 {
        return 0;
    }
    let slice = std::slice::from_raw_parts(data, len);
    engine.feed(slice) as i32
}

/// Number of bytes waiting to be written to the socket.
///
/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_out_len(handle: EngineHandle) -> usize {
    match as_engine(handle) {
        Some(engine) => engine.outbox_len(),
        None => 0,
    }
}

/// Copy pending outgoing bytes into `buf` and consume them.
///
/// Returns the number of bytes written, or `usize::MAX` when `cap` is too small
/// (nothing is consumed in that case, so the caller can grow and retry).
///
/// # Safety
/// `buf` must be writable for `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_take_out(
    handle: EngineHandle,
    buf: *mut u8,
    cap: usize,
) -> usize {
    let Some(engine) = as_engine(handle) else {
        return usize::MAX;
    };
    let len = engine.outbox_len();
    if len == 0 {
        return 0;
    }
    if cap < len || buf.is_null() {
        return usize::MAX;
    }
    let bytes = engine.take_outbox();
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf, len);
    len
}

/// Number of bytes the encoded event batch would occupy.
///
/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_event_len(handle: EngineHandle) -> usize {
    match as_engine(handle) {
        Some(engine) => engine.encode_pending_events().len(),
        None => 0,
    }
}

/// Encode pending events into `buf` and consume them.
///
/// Same `usize::MAX` contract as [`bsh_engine_take_out`].
///
/// # Safety
/// `buf` must be writable for `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_poll(
    handle: EngineHandle,
    buf: *mut u8,
    cap: usize,
) -> usize {
    let Some(engine) = as_engine(handle) else {
        return usize::MAX;
    };
    let blob = engine.encode_pending_events();
    if blob.is_empty() {
        return 0;
    }
    if cap < blob.len() || buf.is_null() {
        return usize::MAX;
    }
    std::ptr::copy_nonoverlapping(blob.as_ptr(), buf, blob.len());
    engine.clear_events();
    blob.len()
}

/// 1 when the stream is broken and the connection must be dropped.
///
/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_fatal(handle: EngineHandle) -> u8 {
    match as_engine(handle) {
        Some(engine) => u8::from(engine.fatal.is_some()),
        None => 1,
    }
}

/// Granted session mode: 0 exec, 1 shell.
///
/// # Safety
/// `handle` must be a live engine.
#[no_mangle]
pub unsafe extern "C" fn bsh_engine_mode(handle: EngineHandle) -> u8 {
    match as_engine(handle) {
        Some(engine) => engine.mode.as_u8(),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::{encode_payload, take_frame, Envelope, ExitFlags, Message, PROTOCOL_VERSION};
    use std::ffi::CString;

    fn server_bytes(id: u32, message: Message) -> Vec<u8> {
        let payload = encode_payload(&Envelope::new(id, message));
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    /// Pull everything the engine wants to send, exactly like the JNI bridge
    /// does: ask for the length, allocate, then take.
    unsafe fn take_out(handle: EngineHandle) -> Vec<u8> {
        let len = bsh_engine_out_len(handle);
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; len];
        let written = bsh_engine_take_out(handle, buf.as_mut_ptr(), buf.len());
        assert_eq!(written, len);
        buf
    }

    unsafe fn poll(handle: EngineHandle) -> Vec<u8> {
        let len = bsh_engine_event_len(handle);
        if len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; len];
        let written = bsh_engine_poll(handle, buf.as_mut_ptr(), buf.len());
        assert_eq!(written, len);
        buf
    }

    /// Minimal parser for the event batch, mirroring the Kotlin side.
    fn parse_events(blob: &[u8]) -> Vec<(u8, u32, i32, u8, Vec<u8>)> {
        assert!(blob.len() >= 4, "event batch is too short");
        let mut p = 0usize;
        let count = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap()) as usize;
        p += 4;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = blob[p];
            p += 1;
            let id = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap());
            p += 4;
            let code = i32::from_be_bytes(blob[p..p + 4].try_into().unwrap());
            p += 4;
            let flags = blob[p];
            p += 1;
            let len = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap()) as usize;
            p += 4;
            let payload = blob[p..p + len].to_vec();
            p += len;
            out.push((kind, id, code, flags, payload));
        }
        assert_eq!(p, blob.len(), "trailing bytes after the event batch");
        out
    }

    #[test]
    fn the_c_abi_round_trips_a_whole_session() {
        unsafe {
            let handle = bsh_engine_new();
            assert!(!handle.is_null());

            // Handshake.
            let token = CString::new("s3cret").unwrap();
            let client = CString::new("bshell test").unwrap();
            bsh_engine_hello(handle, token.as_ptr(), client.as_ptr(), 0);
            let out = take_out(handle);
            let mut buf = out;
            let hello = take_frame(&mut buf, 1 << 20).unwrap().unwrap();
            assert!(buf.is_empty());
            assert!(matches!(hello.message, Message::Hello { .. }));

            // Server accepts and reports shell mode.
            let bytes = server_bytes(
                0,
                Message::HelloOk {
                    version: PROTOCOL_VERSION,
                    server: "bsh-server 0.1.0".into(),
                    os: "windows/x86_64".into(),
                    mode: bshell_proto::SessionMode::Shell,
                    cwd: "C:\\".into(),
                    shell: "cmd.exe".into(),
                    // 32 字节合法令牌 = 这台执行端支持会话保活。给了它，
                    // `session_*` 那几条的「能不能发」判断才走真分支。
                    attach_token: (0u8..32).collect(),
                },
            );
            assert_eq!(bsh_engine_feed(handle, bytes.as_ptr(), bytes.len()), 1);
            assert_eq!(bsh_engine_mode(handle), 1);
            let events = parse_events(&poll(handle));
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].0, EventKind::HelloOk as u8);

            // Run a command.
            let cmd = CString::new("echo hi").unwrap();
            let id = bsh_engine_exec(handle, cmd.as_ptr(), 1500);
            assert_eq!(id, 1);
            let out = take_out(handle);
            let mut buf = out;
            let exec = take_frame(&mut buf, 1 << 20).unwrap().unwrap();
            assert_eq!(exec.id, 1);
            assert!(matches!(exec.message, Message::Exec { .. }));

            // Stream output and an exit code back.
            let mut bytes = server_bytes(
                1,
                Message::Stdout {
                    data: b"hi\r\n".to_vec(),
                },
            );
            bytes.extend_from_slice(&server_bytes(
                1,
                Message::Exit {
                    code: 0,
                    duration_ms: 12,
                    flags: ExitFlags::empty(),
                },
            ));
            assert_eq!(bsh_engine_feed(handle, bytes.as_ptr(), bytes.len()), 2);
            let events = parse_events(&poll(handle));
            assert_eq!(events.len(), 2);
            assert_eq!(events[0], (EventKind::Stdout as u8, 1, 0, 0, b"hi\r\n".to_vec()));
            assert_eq!(events[1].0, EventKind::Exit as u8);
            assert_eq!(events[1].1, 1);
            assert_eq!(events[1].2, 0);

            assert_eq!(bsh_engine_fatal(handle), 0);
            bsh_engine_free(handle);
        }
    }

    #[test]
    fn buffers_that_are_too_small_consume_nothing() {
        unsafe {
            let handle = bsh_engine_new();
            let bytes = server_bytes(
                1,
                Message::Stdout {
                    data: b"some output".to_vec(),
                },
            );
            bsh_engine_feed(handle, bytes.as_ptr(), bytes.len());

            let needed = bsh_engine_event_len(handle);
            assert!(needed > 0);

            let mut tiny = [0u8; 2];
            assert_eq!(
                bsh_engine_poll(handle, tiny.as_mut_ptr(), tiny.len()),
                usize::MAX
            );
            // The events are still there.
            assert_eq!(bsh_engine_event_len(handle), needed);

            let mut exact = vec![0u8; needed];
            assert_eq!(
                bsh_engine_poll(handle, exact.as_mut_ptr(), exact.len()),
                needed
            );
            assert_eq!(bsh_engine_event_len(handle), 0);
            bsh_engine_free(handle);
        }
    }

    #[test]
    fn jni_indices_match_what_the_oracle_printed() {
        use jni_abi::*;
        // These numbers come from .tools/jni-oracle/jni-oracle.exe. If they ever
        // change, the bridge would call the wrong function and crash the app.
        assert_eq!(FIND_CLASS, 6);
        assert_eq!(THROW_NEW, 14);
        assert_eq!(EXCEPTION_OCCURRED, 15);
        assert_eq!(EXCEPTION_CLEAR, 17);
        assert_eq!(DELETE_LOCAL_REF, 23);
        assert_eq!(NEW_STRING_UTF, 167);
        assert_eq!(GET_STRING_UTF_CHARS, 169);
        assert_eq!(RELEASE_STRING_UTF_CHARS, 170);
        assert_eq!(GET_ARRAY_LENGTH, 171);
        assert_eq!(NEW_BYTE_ARRAY, 176);
        assert_eq!(GET_BYTE_ARRAY_ELEMENTS, 184);
        assert_eq!(RELEASE_BYTE_ARRAY_ELEMENTS, 192);
        assert_eq!(SET_BYTE_ARRAY_REGION, 208);
        for index in [
            FIND_CLASS,
            THROW_NEW,
            EXCEPTION_OCCURRED,
            EXCEPTION_CLEAR,
            DELETE_LOCAL_REF,
            NEW_STRING_UTF,
            GET_STRING_UTF_CHARS,
            RELEASE_STRING_UTF_CHARS,
            GET_ARRAY_LENGTH,
            NEW_BYTE_ARRAY,
            GET_BYTE_ARRAY_ELEMENTS,
            RELEASE_BYTE_ARRAY_ELEMENTS,
            SET_BYTE_ARRAY_REGION,
        ] {
            assert!(index < FUNCTION_TABLE_LEN, "index {index} is out of range");
        }
    }

    #[test]
    fn null_handles_are_handled_without_crashing() {
        unsafe {
            assert_eq!(bsh_engine_feed(std::ptr::null_mut(), [1u8, 2].as_ptr(), 2), -1);
            assert_eq!(bsh_engine_ping(std::ptr::null_mut()), 0);
            assert_eq!(bsh_engine_out_len(std::ptr::null_mut()), 0);
            assert_eq!(bsh_engine_fatal(std::ptr::null_mut()), 1);
            bsh_engine_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn empty_input_is_ignored() {
        unsafe {
            let handle = bsh_engine_new();
            assert_eq!(bsh_engine_feed(handle, std::ptr::null(), 0), 0);
            assert_eq!(bsh_engine_feed(handle, b"x".as_ptr(), 0), 0);
            assert_eq!(bsh_engine_event_len(handle), 0);
            bsh_engine_free(handle);
        }
    }
}
