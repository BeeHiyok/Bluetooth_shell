/*
 * 本文件由蓝牙命令工具（BSH / bsh_miuix）改写自 Termux 项目的同名文件。
 *
 * 来源：termux/termux-app · terminal-emulator · com.termux.terminal.TerminalSession
 *       commit 8629e632fcb95da272221be327db653fb24befe9（2026-09-26）
 *       https://github.com/termux/termux-app
 * 许可：Apache-2.0（见仓库根目录 licenses/Apache-2.0.txt）
 *
 * 依 Apache-2.0 第 4 条声明对本文件的修改：
 *   1. 去掉全部 JNI / 原生 pty 相关逻辑（上游的 JNI.createSubprocess、
 *      读线程、SIGKILL、FileDescriptor 反射等一概不要）——本项目的终端会话与 pty
 *      由自有的 Rust 核心（bshell-core）负责，Kotlin 侧只需收发字节。
 *   2. 因此本类不再"创建并管理子进程"，只保留 TerminalView 真正用到的公开面：
 *      getEmulator / updateSize / write / writeCodePoint，外加本项目需要的
 *      appendRemoteBytes（收远端输出）与 Host 回调（发输入、报告尺寸变化）。
 *   3. 其余语义（UTF-8 输入编码、标题/剪贴板/响铃/颜色回调）与上游保持一致。
 */
package com.termux.terminal;

import java.nio.charset.StandardCharsets;
import java.util.UUID;

/**
 * 一次终端会话在 Kotlin 侧的"门面"：持有 {@link TerminalEmulator}，把字节在两个方向搬。
 *
 * <p>与上游同名类的区别只有一处：**不自己建 pty**。上游在这里用 JNI 起子进程并开读线程；
 * 本项目已经有 Rust 侧的会话与 pty（`bshell-core`），所以这里改成由外部驱动：
 * <ul>
 *   <li>远端 → 本地：外部调用 {@link #appendRemoteBytes(byte[])}</li>
 *   <li>本地 → 远端：本类通过 {@link Host#onInput(byte[])} 交出去</li>
 *   <li>尺寸变化：本类通过 {@link Host#onResize(int, int, int, int)} 交出去（同时触发重排）</li>
 * </ul>
 */
public final class TerminalSession extends TerminalOutput {

    private static final String LOG_TAG = "TerminalSession";

    /** 会话句柄（上游同样有这个公开字段，尽量保持一致）。 */
    public final String mHandle = UUID.randomUUID().toString();

    /** 会话名（上游有；本项目暂未使用，保留以免调用方按旧代码取值）。 */
    public String mSessionName;

    /** 本类与宿主（本项目的会话层）之间的接口。 */
    public interface Host {
        /** 要把这些字节写到远端（STDIN）。 */
        void onInput(byte[] data);

        /** 终端尺寸变了：列、行、单元格像素宽高。宿主据此给远端发 RESIZE。 */
        void onResize(int columns, int rows, int cellWidthPixels, int cellHeightPixels);

        /** 终端标题变了（远端设置 OSC 0/2 时）。 */
        void onTitle(String title);
    }

    private final Integer mTranscriptRows;
    private TerminalSessionClient mClient;
    private Host mHost;
    private TerminalEmulator mEmulator;
    private boolean mRunning = true;
    private int mExitStatus = 0;
    private String mCwd = "";

    /** 输入编码用的临时缓冲（与上游同尺寸：最多 1 个 ESC + 4 字节 UTF-8）。 */
    private final byte[] mUtf8InputBuffer = new byte[5];

    public TerminalSession(Integer transcriptRows, TerminalSessionClient client) {
        mTranscriptRows = transcriptRows;
        mClient = client;
    }

    /** 宿主必须在开始收发之前装上。 */
    public void setHost(Host host) {
        mHost = host;
    }

    public void updateTerminalSessionClient(TerminalSessionClient client) {
        mClient = client;
        if (mEmulator != null) mEmulator.updateTerminalSessionClient(client);
    }

    public TerminalEmulator getEmulator() {
        return mEmulator;
    }

    /** 按当前尺寸建立仿真器（首次或复位后调用）。 */
    public void initializeEmulator(int columns, int rows, int cellWidthPixels, int cellHeightPixels) {
        mEmulator = new TerminalEmulator(this, columns, rows, cellWidthPixels, cellHeightPixels,
            mTranscriptRows, mClient);
    }

    /**
     * 尺寸变化：先让仿真器**重排**（这是 Termux 的 reflow 实现，缩放不会再出现
     * 提示符重复/叠字），再通知宿主给远端发 RESIZE。
     */
    public void updateSize(int columns, int rows, int cellWidthPixels, int cellHeightPixels) {
        if (mEmulator == null) {
            initializeEmulator(columns, rows, cellWidthPixels, cellHeightPixels);
        } else {
            mEmulator.resize(columns, rows, cellWidthPixels, cellHeightPixels);
        }
        if (mHost != null) mHost.onResize(columns, rows, cellWidthPixels, cellHeightPixels);
    }

    /** 远端来了一批输出 → 喂给仿真器。 */
    public void appendRemoteBytes(byte[] data) {
        if (data == null || data.length == 0) return;
        if (mEmulator == null) return;
        mEmulator.append(data, data.length);
        if (mClient != null) mClient.onTextChanged(this);
    }

    /** 远端已经断开：会话不再接收输出。 */
    public void markFinished(int exitStatus) {
        mRunning = false;
        mExitStatus = exitStatus;
        if (mClient != null) mClient.onSessionFinished(this);
    }

    public void reset() {
        if (mEmulator != null) mEmulator.reset();
    }

    public void finishIfRunning() {
        mRunning = false;
    }

    public synchronized boolean isRunning() {
        return mRunning;
    }

    public synchronized int getExitStatus() {
        return mExitStatus;
    }

    /** 本项目里 pty 在 Rust 侧，Kotlin 侧没有 pid 可报（上游用它给执行端发信号）。 */
    public int getPid() {
        return -1;
    }

    public String getCwd() {
        return mCwd;
    }

    public String getTitle() {
        return (mEmulator == null) ? null : mEmulator.getTitle();
    }

    // ------------------------------------------------------------------
    // TerminalOutput：仿真器要"往外写"时走这里 —— 也就是发往远端
    // ------------------------------------------------------------------

    @Override
    public void write(byte[] data, int offset, int count) {
        if (mHost == null || count <= 0) return;
        byte[] out;
        if (offset == 0 && count == data.length) {
            out = data;
        } else {
            out = new byte[count];
            System.arraycopy(data, offset, out, 0, count);
        }
        mHost.onInput(out);
    }

    /**
     * 敲进去一个码点（软键盘/IME 走这条路）。
     *
     * <p>编码规则与上游逐字一致：可选先发一个 ESC（Alt 组合），然后按 UTF-8 编码。
     */
    public void writeCodePoint(boolean prependEscape, int codePoint) {
        if (codePoint > 1114111 || (codePoint >= 0xD800 && codePoint <= 0xDFFF)) {
            throw new IllegalArgumentException("Invalid code point: " + codePoint);
        }

        int bufferPosition = 0;
        if (prependEscape) mUtf8InputBuffer[bufferPosition++] = 27;

        if (codePoint <= 0b1111111) {
            mUtf8InputBuffer[bufferPosition++] = (byte) codePoint;
        } else if (codePoint <= 0b11111111111) {
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b11000000 | (codePoint >> 6));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | (codePoint & 0b111111));
        } else if (codePoint <= 0b1111111111111111) {
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b11100000 | (codePoint >> 12));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | ((codePoint >> 6) & 0b111111));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | (codePoint & 0b111111));
        } else {
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b11110000 | (codePoint >> 18));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | ((codePoint >> 12) & 0b111111));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | ((codePoint >> 6) & 0b111111));
            mUtf8InputBuffer[bufferPosition++] = (byte) (0b10000000 | (codePoint & 0b111111));
        }

        byte[] out = new byte[bufferPosition];
        System.arraycopy(mUtf8InputBuffer, 0, out, 0, bufferPosition);
        write(out, 0, out.length);
    }

    /** 便捷重载（上游 TerminalOutput 的 write(String) 已是 final，这里换个名字避免歧义）。 */
    public void writeString(String data) {
        if (data == null) return;
        byte[] bytes = data.getBytes(StandardCharsets.UTF_8);
        write(bytes, 0, bytes.length);
    }

    @Override
    public void titleChanged(String oldTitle, String newTitle) {
        if (mClient != null) mClient.onTitleChanged(this);
        if (mHost != null) mHost.onTitle(newTitle);
    }

    @Override
    public void onCopyTextToClipboard(String text) {
        if (mClient != null) mClient.onCopyTextToClipboard(this, text);
    }

    @Override
    public void onPasteTextFromClipboard() {
        if (mClient != null) mClient.onPasteTextFromClipboard(this);
    }

    @Override
    public void onBell() {
        if (mClient != null) mClient.onBell(this);
    }

    @Override
    public void onColorsChanged() {
        if (mClient != null) mClient.onColorsChanged(this);
    }
}
