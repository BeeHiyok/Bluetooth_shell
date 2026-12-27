// Termux 终端仿真核心（termux-emulator）。
//
// 来源、许可与对本模块的修改：见同目录 README-UPSTREAM.md
// （上游 termux/termux-app 的 terminal-emulator，Apache-2.0）。
//
// 说明：这里的 Java 源码**保持上游原样**，唯一例外是 com/termux/terminal/TerminalSession.java
// —— 那个文件被改写成不含 JNI/pty 的替身（本项目 pty 在 Rust 侧），文件头有逐条声明。
plugins {
    id("com.android.library")
}

android {
    namespace = "com.termux.terminal"
    compileSdk = 36

    defaultConfig {
        minSdk = 26
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    // TerminalSessionClient 的参数上带着 @NonNull/@Nullable，消费方（Kotlin 胶水）
    // 要编译期可见 —— 所以用 api 而不是 implementation。
    api("androidx.annotation:annotation:1.9.1")
}
