// 版本矩阵是实测出来的，不是抄的：
//   Gradle 9.8.0 + AGP 9.4.1 + Kotlin 2.4.20(compose 插件同版本) + compileSdk 36
// AGP 9 起 Kotlin 支持内置，所以这里**没有** org.jetbrains.kotlin.android。
plugins {
    id("com.android.application") version "9.4.1" apply false
    // 终端那两个模块（:termux-emulator / :termux-view）是 Android 库模块
    // —— 上游 Termux 就是 lib 模块，保持同一种形态最小改动。
    id("com.android.library") version "9.4.1" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.20" apply false
}
