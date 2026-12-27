// Termux 终端视图（termux-view）。
//
// 来源、许可与对本模块的修改：见同目录 README-UPSTREAM.md
// （上游 termux/termux-app 的 terminal-view，Apache-2.0）。
//
// 本模块源码**保持上游原样**（TerminalView / TerminalRenderer / TerminalViewClient /
// GestureAndScaleRecognizer / support/ / textselection/ 及其 res/）。
plugins {
    id("com.android.library")
}

android {
    namespace = "com.termux.view"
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
    // 上游就是这么依赖的：terminal-view 把 emulator 作为 api 暴露出去
    // （消费方要用到 TerminalSession / TerminalEmulator 类型）。
    api(project(":termux-emulator"))
    api("androidx.annotation:annotation:1.9.1")
}
