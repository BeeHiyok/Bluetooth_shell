/*
 * 本文件是蓝牙命令工具（BSH / bsh_miuix）新增的，**不是** Termux 的源码。
 * 许可：Apache-2.0（与本模块其余部分一致，见同目录 README-UPSTREAM.md 与仓库根 NOTICE.md 第三节）
 *
 * 为什么需要它 ✗：`TerminalRow.mLineWrap` 是**包内可见**的（没有 public 访问器）✓，
 * 而本项目的接线层在应用模块（不同包 ✗）—— 直接读不到 ✓。
 * 放在同一个包里就合法了 ✓ 而且**不必改上游任何一个文件** ✓
 * （宁可新增一个 8 行的小文件，也不去动上游的类 ✗）。
 */
package com.termux.terminal;

/** 把 {@link TerminalRow} 的折行标记暴露给本项目的接线层。 */
public final class BshRowFlags {

    private BshRowFlags() {
    }

    /**
     * 这一行是不是"因为写满而被折行、下一行是它的续行" ✓
     *
     * <p>用途：判断某一行是不是**逻辑行的第一行** ✓ ——
     * 提示符在窄屏/大字号下会折成两行 ✓，第一行（含路径）可能被顶进回滚历史 ✗
     * 接线层据此把视图上移，让整条逻辑行可见 ✓（见 `MiuixTerminal.ensureCursorLineStartVisible`）。
     */
    public static boolean isLineWrapped(TerminalRow row) {
        return row != null && row.mLineWrap;
    }
}
