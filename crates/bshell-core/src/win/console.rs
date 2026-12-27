//! Windows 控制台事件处理。
//!
//! 默认情况下按 Ctrl+C 会**直接杀进程**——`Drop` 不执行，于是
//! `WSASetService` 注册的 SDP 记录和监听套接字都靠操作系统兜底清理。
//! 实践中这会在蓝牙栈里留下半开的 ACL 链路，导致对端紧接着的连接尝试失败。
//!
//! 装一个处理函数，把 Ctrl+C 变成「优雅退出」：通知主循环停止、关掉监听套接字
//! （让阻塞中的 `accept()` 立刻返回），然后正常走 `Drop` 注销 SDP、关闭套接字。
//!
//! 注意处理函数运行在系统新建的线程上，而且系统只给几秒钟；所以这里只做
//! 「置标志 + 关套接字」这种立刻能返回的事，真正的清理交给主线程。

#![cfg(windows)]

use std::sync::OnceLock;

type Handler = Box<dyn Fn() + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();

const CTRL_C_EVENT: u32 = 0;
const CTRL_BREAK_EVENT: u32 = 1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

unsafe extern "system" fn trampoline(ctrl_type: u32) -> i32 {
    // 只接管 Ctrl+C / Ctrl+Break。关窗口、注销、关机这些事件交给系统默认处理，
    // 免得卡住关机流程。
    if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
        if let Some(handler) = HANDLER.get() {
            handler();
        }
        return 1; // 已处理
    }
    0
}

/// 注册一个在 Ctrl+C 时运行的函数。重复调用只有第一次生效。
///
/// 返回 false 表示已经有处理函数了，或者系统拒绝了注册。
pub fn on_ctrl_c<F: Fn() + Send + Sync + 'static>(handler: F) -> bool {
    if HANDLER.set(Box::new(handler)).is_err() {
        return false;
    }
    unsafe { SetConsoleCtrlHandler(Some(trampoline), 1) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn registering_a_handler_succeeds_once() {
        // 这个测试会真的注册一个控制台处理函数；进程本来就有控制台，
        // 注册应该成功。第二次必须失败（只能有一个）。
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let first = on_ctrl_c(|| {
            CALLS.fetch_add(1, Ordering::Relaxed);
        });
        assert!(first, "the first registration should succeed");
        assert!(
            !on_ctrl_c(|| {}),
            "only one handler may be registered per process"
        );
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);
    }
}
