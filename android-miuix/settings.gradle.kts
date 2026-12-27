// bsh_miuix（-m 分叉版）的独立构建。
//
// 为什么不塞进 android/ 里加 flavor：MIUIX 0.8.8 要求 Kotlin 2.4 / Compose 1.10 /
// AGP 9 / compileSdk 36，而 android/ 是 Kotlin 1.9.24 + AGP 8.5.2 + compileSdk 34。
// 硬塞进去会把已经验证过的两端构建一起搞坏（见 docs/agent/07-hard-rules.md §4.x
// 那类"改一处坏一片"的教训）。分叉出来之后：
//
//   android/        Kotlin 1.9  —— 原版（View + XML），保持稳定、零改动
//   android-miuix/  Kotlin 2.4  —— MIUIX 版（Compose），-m 后缀
//
// 两边共用同一份 Rust 核心（bsh_miuix/crates/bshell-android）与同一个协议。

pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "BluetoothShellMiuix"
include(":app")

// 终端仿真与渲染：直接用 Termux 的两个库模块（上游源码原样引入，Apache-2.0）。
// 来源、许可与修改声明见仓库根 NOTICE.md 第三节；模块内各自有 README-UPSTREAM.md。
include(":termux-emulator")
include(":termux-view")
